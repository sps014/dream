//! Expression lowering to [`Operand`]/[`Rvalue`]/[`Place`], including the short-circuiting forms
//! (`&&`/`||`/`?:`) and `await`. Split out of `lower.rs`; these are methods on the parent's
//! private `Lowerer`.

use super::*;
use crate::int_ty::IntTy;
use crate::{BinOp, UnOp};
use dream_hir::{LocalId, Overflow};

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Writes {
    None,
    Globals,
    Locals,
}

impl Writes {
    fn can_rebind(self, expr: &HExpr) -> bool {
        match expr.kind {
            HExprKind::Var(Binding::Global(_)) => self >= Self::Globals,
            HExprKind::Var(Binding::Local(_)) => self >= Self::Locals,
            _ => false,
        }
    }
}

fn writes(expr: &HExpr, interner: &TypeInterner) -> Writes {
    use HExprKind as K;
    match &expr.kind {
        K::IntLit(_)
        | K::FloatLit(_)
        | K::BoolLit(_)
        | K::CharLit(_)
        | K::StringLit(_)
        | K::EnumValue(_)
        | K::SizeOf(_)
        | K::AlignOf(_)
        | K::Var(_) => Writes::None,
        K::Unary { operand, .. }
        | K::Field { obj: operand, .. }
        | K::Cast(operand)
        | K::ArrayLen(operand)
        | K::StrLen(operand)
        | K::StrByteSize(operand) => writes(operand, interner),
        K::Binary { lhs, rhs, .. }
        | K::Index {
            array: lhs,
            index: rhs,
        } => writes(lhs, interner).max(writes(rhs, interner)),
        K::Sequence {
            before,
            value,
            after,
            ..
        } if before.is_empty() && after.is_empty() => writes(value, interner),
        // Ref parameters and mutable captures use cells. A callee can change a cell but
        // cannot rebind the caller's local that points to it.
        K::Call { args, .. } => writes_arguments(args, interner).max(Writes::Globals),
        K::MethodCall { receiver, .. } if interner.is_value_type(receiver.ty) => Writes::Locals,
        K::MethodCall { receiver, args, .. }
        | K::InterfaceCall { receiver, args, .. }
        | K::IndirectCall {
            target: receiver,
            args,
            ..
        } => writes(receiver, interner)
            .max(writes_arguments(args, interner))
            .max(Writes::Globals),
        _ => Writes::Locals,
    }
}

fn writes_arguments(args: &[HExpr], interner: &TypeInterner) -> Writes {
    args.iter()
        .map(|arg| writes(arg, interner))
        .max()
        .unwrap_or(Writes::None)
}

impl Lowerer<'_> {
    /// True when `op` at result type `ty` has inputs it cannot represent, so a checked op needs
    /// a runtime check. Unsigned division cannot overflow.
    fn can_overflow(&self, op: BinOp, ty: TypeId) -> bool {
        let Some(int) = IntTy::of_prim(self.interner, ty, self.layouts.target.ptr_size) else {
            return false;
        };
        match op {
            BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Shl | BinOp::Shr => true,
            BinOp::Div | BinOp::Rem => int.signed(),
            _ => false,
        }
    }

    /// Selects the integer constant width from the literal's static type: `long`/`ulong` lower to a
    /// 64-bit [`Const::Long`], everything else (`int`/`uint`/`byte`) to a 32-bit [`Const::Int`].
    fn int_const(&self, ty: TypeId, v: i64) -> Const {
        match IntTy::of(self.interner, ty, self.layouts.target.ptr_size) {
            Some(int) if int.is_64() => Const::Long(int.wrap(v as i128)),
            Some(int) => Const::Int(int.wrap(v as i128)),
            None => Const::Int(v),
        }
    }

    /// Selects the float constant width from the literal's static type: `float` lowers to a 32-bit
    /// [`Const::F32`], `float16` to a rounded-to-nearest-even [`Const::F16`], `double` (and anything
    /// else) to a 64-bit [`Const::Float`].
    fn float_const(&self, ty: TypeId, v: f64) -> Const {
        match self.interner.kind(ty) {
            TyKind::Prim(PrimTy::Float) => Const::F32(v as f32),
            TyKind::Prim(PrimTy::Float16) => Const::F16(half::f16::from_f64(v).to_bits()),
            _ => Const::Float(v),
        }
    }

    /// Lowers an expression to an operand, materializing computation into a fresh temporary.
    pub(super) fn lower_operand(&mut self, e: &HExpr) -> Operand {
        dream_syntax::stack::grow(|| self.lower_operand_inner(e))
    }

    fn lower_operand_inner(&mut self, e: &HExpr) -> Operand {
        match &e.kind {
            HExprKind::IntLit(v) => Operand::Const(self.int_const(e.ty, *v)),
            HExprKind::SizeOf(ty) => Operand::Const(Const::Int(
                self.layouts.size_align(self.interner, *ty).0 as i64,
            )),
            HExprKind::AlignOf(ty) => Operand::Const(Const::Int(
                self.layouts.size_align(self.interner, *ty).1 as i64,
            )),
            HExprKind::FloatLit(v) => Operand::Const(self.float_const(e.ty, *v)),
            HExprKind::BoolLit(v) => Operand::Const(Const::Bool(*v)),
            HExprKind::CharLit(v) => Operand::Const(Const::Char(*v)),
            HExprKind::StringLit(s) => Operand::Const(Const::Str(s.clone())),
            HExprKind::EnumValue(v) => Operand::Const(Const::Int(*v)),
            HExprKind::Var(Binding::Local(l)) => Operand::Copy(Place::Local(self.mir_local(*l))),
            HExprKind::Var(Binding::Global(g)) => {
                if let Some(v) = self.const_ints.get(&g.0) {
                    Operand::Const(self.int_const(e.ty, *v))
                } else {
                    Operand::Copy(Place::Global(super::super::Global(g.0)))
                }
            }
            HExprKind::Binary { op, .. } if op.is_logical() => self.lower_short_circuit(e),
            HExprKind::Ternary { .. } => self.lower_ternary(e),
            HExprKind::Sequence {
                before,
                value,
                after,
                ..
            } if after.is_empty() => {
                self.lower_block(before);
                self.lower_operand(value)
            }
            // In a coroutine, `await` is a suspend point that splits the current block; elsewhere the
            // outer await is a no-op wrapper (the value is the inner future expression).
            HExprKind::Await(inner) => {
                if self.async_coroutine {
                    self.lower_await(e)
                } else {
                    self.lower_operand(inner)
                }
            }
            _ => {
                let rv = self.lower_rvalue(e);
                let temp = self.b.new_temp(e.ty);
                self.b.assign(Place::Local(temp), rv);
                Operand::Copy(Place::Local(temp))
            }
        }
    }

    /// A variable operand names storage until the consuming MIR instruction executes.
    /// Capture its value before lowering a sibling that could change the storage.
    fn sequenced_operand(&mut self, expr: &HExpr, before_effect: Writes) -> Operand {
        let operand = self.lower_operand(expr);
        let mut expr = expr;
        while let HExprKind::Sequence {
            value,
            after,
            by_ref: false,
            ..
        } = &expr.kind
        {
            if !after.is_empty() {
                break;
            }
            expr = value;
        }
        let value_type = self.interner.is_value_type(expr.ty);
        let aliases_value_place = value_type
            && before_effect >= Writes::Globals
            && matches!(expr.kind, HExprKind::Field { .. } | HExprKind::Index { .. });
        if (before_effect.can_rebind(expr) || aliases_value_place)
            && matches!(operand, Operand::Copy(_))
        {
            // Unnamed aggregate temporaries may borrow the source place in codegen.
            let saved = if value_type {
                self.b.new_local(expr.ty, Some("__operand_value".into()))
            } else {
                self.b.new_temp(expr.ty)
            };
            self.b.assign(Place::Local(saved), Rvalue::Use(operand));
            Operand::Copy(Place::Local(saved))
        } else {
            operand
        }
    }

    fn lower_arguments<'e>(
        &mut self,
        args: impl IntoIterator<Item = &'e HExpr, IntoIter: Clone>,
    ) -> Vec<Operand> {
        let args = args.into_iter();
        let mut last_global = 0;
        let mut last_local = 0;
        for (i, arg) in args.clone().enumerate() {
            let effect = writes(arg, self.interner);
            if effect >= Writes::Globals {
                last_global = i;
            }
            if effect >= Writes::Locals {
                last_local = i;
            }
        }
        args.enumerate()
            .map(|(i, arg)| {
                let later = if i < last_local {
                    Writes::Locals
                } else if i < last_global {
                    Writes::Globals
                } else {
                    Writes::None
                };
                self.sequenced_operand(arg, later)
            })
            .collect()
    }

    fn binary_operand(&mut self, expr: &HExpr, op: BinOp, before_effect: Writes) -> Operand {
        let operand = self.sequenced_operand(expr, before_effect);
        // An untyped Long payload above ulong's midpoint would compare as negative.
        if op.is_comparison()
            && matches!(operand, Operand::Const(Const::Long(v)) if v < 0)
            && IntTy::of(self.interner, expr.ty, self.layouts.target.ptr_size) == Some(IntTy::ULong)
        {
            let local = self.b.new_temp(expr.ty);
            self.b.assign(Place::Local(local), Rvalue::Use(operand));
            Operand::Copy(Place::Local(local))
        } else {
            operand
        }
    }

    /// Lowers an expression into an rvalue (the form usable on an assignment RHS).
    pub(super) fn lower_rvalue(&mut self, e: &HExpr) -> Rvalue {
        dream_syntax::stack::grow(|| self.lower_rvalue_inner(e))
    }

    fn lower_rvalue_inner(&mut self, e: &HExpr) -> Rvalue {
        match &e.kind {
            HExprKind::Binary {
                op,
                lhs,
                rhs,
                overflow,
            } if !op.is_logical() => {
                let l = self.binary_operand(lhs, *op, writes(rhs, self.interner));
                let r = self.binary_operand(rhs, *op, Writes::None);
                if *overflow == Overflow::Checked && self.can_overflow(*op, e.ty) {
                    Rvalue::CheckedBinary(*op, l, r)
                } else {
                    Rvalue::Binary(*op, l, r)
                }
            }
            HExprKind::Unary {
                op,
                operand,
                overflow,
            } => {
                let o = self.lower_operand(operand);
                if *op == UnOp::Neg
                    && *overflow == Overflow::Checked
                    && IntTy::of_prim(self.interner, e.ty, self.layouts.target.ptr_size).is_some()
                {
                    Rvalue::CheckedNeg(o)
                } else {
                    Rvalue::Unary(*op, o)
                }
            }
            HExprKind::Call { callee, args } => {
                let lowered = self.lower_arguments(args);
                Rvalue::Call {
                    callee: self.lower_callee(callee),
                    args: lowered,
                }
            }
            HExprKind::MethodCall {
                receiver,
                callee,
                args,
            } => {
                // Value methods receive the address of their receiver and may mutate it.
                let later = if self.interner.is_value_type(receiver.ty) {
                    Writes::None
                } else {
                    writes_arguments(args, self.interner)
                };
                let mut lowered = vec![self.sequenced_operand(receiver, later)];
                lowered.extend(self.lower_arguments(args));
                Rvalue::Call {
                    callee: self.lower_callee(callee),
                    args: lowered,
                }
            }
            HExprKind::IndirectCall {
                target,
                sig,
                args,
                env_slot,
                env,
            } => {
                let t = self.sequenced_operand(target, writes_arguments(args, self.interner));
                let lowered = self.lower_arguments(args);
                let env = self.lower_rvalue(env);
                // An argument can itself call a closure and overwrite the shared slot.
                self.b.assign(Place::Global(crate::Global(env_slot.0)), env);
                Rvalue::IndirectCall {
                    target: t,
                    sig: *sig,
                    args: lowered,
                }
            }
            HExprKind::InterfaceCall {
                receiver,
                iface_id,
                method_slot,
                sig,
                args,
            } => {
                let recv = self.sequenced_operand(receiver, writes_arguments(args, self.interner));
                let lowered = self.lower_arguments(args);
                Rvalue::InterfaceCall {
                    receiver: recv,
                    iface_id: *iface_id,
                    method_slot: *method_slot,
                    sig: *sig,
                    args: lowered,
                    ret: e.ty,
                }
            }
            // A function name used as a value becomes its function-table index.
            HExprKind::Var(Binding::Func(callee)) => Rvalue::FuncRef(self.lower_callee(callee)),
            HExprKind::New {
                def,
                ctor,
                args,
                take_params,
                field_inits,
                ..
            } => {
                let lowered = self.lower_arguments(args);
                let new = Rvalue::New {
                    def: *def,
                    ty: e.ty,
                    ctor: ctor.map(|def| crate::NewCtor {
                        field_init: false,
                        def,
                        take_params: take_params.clone(),
                    }),
                    args: lowered,
                };
                if field_inits.is_empty() {
                    new
                } else {
                    let object = self.b.new_temp(e.ty);
                    self.b.assign(Place::Local(object), new);
                    for (field, value) in field_inits {
                        let value = self.lower_rvalue(value);
                        self.b.assign(
                            Place::Field {
                                base: object,
                                field: *field,
                            },
                            value,
                        );
                    }
                    Rvalue::Use(Operand::Copy(Place::Local(object)))
                }
            }
            HExprKind::UnionNew { def, variant, args } => {
                let lowered = self.lower_arguments(args);
                Rvalue::UnionNew {
                    def: *def,
                    ty: e.ty,
                    variant: *variant,
                    args: lowered,
                }
            }
            HExprKind::Field { obj, field } => {
                let base = self.operand_into_local(obj);
                let place = Operand::Copy(Place::Field {
                    base,
                    field: *field,
                });
                if self
                    .layouts
                    .get(obj.ty)
                    .and_then(|s| s.fields.get(*field))
                    .is_some_and(|f| f.is_weak || f.is_unowned)
                {
                    Rvalue::ObservedLoad(place)
                } else {
                    Rvalue::Use(place)
                }
            }
            HExprKind::Index { array, index } => {
                let (base, idx) = self.index_operands(array, index);
                Rvalue::Use(Operand::Copy(Place::index(base, idx)))
            }
            HExprKind::Discriminant(v) => Rvalue::Discriminant {
                base: self.lower_operand(v),
                ty: v.ty,
            },
            HExprKind::IsType {
                value,
                target,
                binding,
                static_result,
            } => self.lower_is_type(value, *target, *binding, *static_result),
            HExprKind::Sequence {
                before,
                value,
                after,
                ..
            } => {
                self.lower_block(before);
                let rv = self.lower_rvalue(value);
                if after.is_empty() {
                    return rv;
                }
                let result = self.b.new_temp(value.ty);
                self.b.assign(Place::Local(result), rv);
                self.lower_block(after);
                Rvalue::Use(Operand::Copy(Place::Local(result)))
            }
            HExprKind::TypeName { value } => Rvalue::TypeName(self.lower_operand(value)),
            HExprKind::UnionField {
                base,
                union_ty,
                variant,
                field,
            } => Rvalue::UnionField {
                base: self.lower_operand(base),
                ty: *union_ty,
                variant: *variant,
                field: *field,
            },
            HExprKind::ArrayLen(a) => Rvalue::ArrayLen(self.lower_operand(a)),
            HExprKind::Zero
                if !self.interner.is_value_type(e.ty)
                    && (self.interner.is_reference(e.ty) || self.interner.is_niche_union(e.ty)) =>
            {
                Rvalue::Use(Operand::Const(Const::Null))
            }
            HExprKind::Zero => Rvalue::Zero(e.ty),
            HExprKind::StrLen(a) => Rvalue::StrLen(self.lower_operand(a)),
            HExprKind::StrByteSize(a) => Rvalue::StrByteSize(self.lower_operand(a)),
            HExprKind::CharAt(s, i, unchecked) => Rvalue::CharAt(
                self.sequenced_operand(s, writes(i, self.interner)),
                self.lower_operand(i),
                *unchecked,
            ),
            HExprKind::ByteAt(s, i) => Rvalue::ByteAt(
                self.sequenced_operand(s, writes(i, self.interner)),
                self.lower_operand(i),
                false,
            ),
            HExprKind::ArrayNew {
                elem_ty,
                len,
                closure_env,
            } => Rvalue::ArrayNew {
                elem_ty: *elem_ty,
                len: self.lower_operand(len),
                closure_env: *closure_env,
            },
            HExprKind::ToBytes(v) => Rvalue::ToBytes {
                value: self.lower_operand(v),
                ty: v.ty,
                wire: false,
            },
            HExprKind::FromBytes(bytes) => Rvalue::FromBytes {
                bytes: self.lower_operand(bytes),
                ty: e.ty,
                wire: false,
            },
            HExprKind::WireEncode(v) => Rvalue::ToBytes {
                value: self.lower_operand(v),
                ty: v.ty,
                wire: true,
            },
            HExprKind::WireDecode(text) => Rvalue::FromBytes {
                bytes: self.lower_operand(text),
                ty: e.ty,
                wire: true,
            },
            HExprKind::RawLoad(address) => Rvalue::RawLoad {
                address: self.lower_operand(address),
                ty: e.ty,
            },
            HExprKind::RawStore { .. } => {
                crate::internal_error!("raw store must lower as a statement")
            }
            HExprKind::ArraySlotTake {
                elem_ty,
                array,
                index,
            } => {
                let array = self.lower_operand(array);
                let index = self.lower_operand(index);
                Rvalue::ArraySlotTake {
                    elem_ty: *elem_ty,
                    array,
                    index,
                }
            }
            HExprKind::ArrayRealloc {
                elem_ty,
                array,
                new_len,
            } => Rvalue::ArrayRealloc {
                elem_ty: *elem_ty,
                array: self.lower_operand(array),
                new_len: self.lower_operand(new_len),
            },
            HExprKind::ArrayGetUnchecked { array, index } => {
                let (base, idx) = self.index_operands(array, index);
                Rvalue::Use(Operand::Copy(Place::index_unchecked(base, idx)))
            }
            HExprKind::ForceFree(_) => {
                unreachable!(
                    "HExprKind::ForceFree is void-typed and only ever lowered as a bare statement in lower_stmt"
                )
            }
            HExprKind::ArraySetUnchecked { .. } => {
                unreachable!(
                    "HExprKind::ArraySetUnchecked is void-typed and only ever lowered as a bare statement in lower_stmt"
                )
            }
            HExprKind::ArrayElemsCopy { .. } => {
                unreachable!(
                    "HExprKind::ArrayElemsCopy is void-typed and only ever lowered as a bare statement in lower_stmt"
                )
            }
            HExprKind::ArraySlotSwap { .. } => {
                unreachable!(
                    "HExprKind::ArraySlotSwap is void-typed and only ever lowered as a bare statement in lower_stmt"
                )
            }
            HExprKind::ArrayElemsFill { .. } => {
                unreachable!(
                    "HExprKind::ArrayElemsFill is void-typed and only ever lowered as a bare statement in lower_stmt"
                )
            }
            HExprKind::HashCode(e) => Rvalue::HashCode(self.lower_operand(e)),
            // A string's `to_string` is the value itself; as a copy, RC insertion retains it like
            // any other owned string (an identity `ToString` would hand out a +0 reference).
            HExprKind::ToString(e)
                if matches!(self.interner.kind(e.ty), TyKind::Prim(PrimTy::String)) =>
            {
                Rvalue::Use(self.lower_operand(e))
            }
            // An integer constant does not carry its signedness, so the formatter reads it from a
            // typed local (`18446744073709551615uL` must not print as a `long`).
            HExprKind::ToString(e)
                if IntTy::of(self.interner, e.ty, self.layouts.target.ptr_size).is_some() =>
            {
                Rvalue::ToString(Operand::Copy(Place::Local(self.operand_into_local(e))))
            }
            HExprKind::ToString(e) => Rvalue::ToString(self.lower_operand(e)),
            HExprKind::Concat(a, b) => self.lower_concat(a, b),
            HExprKind::EnumName { value, arms } => Rvalue::EnumName {
                value: self.lower_operand(value),
                arms: arms.clone(),
            },
            HExprKind::ArrayLit { elem_ty, elems } => {
                let lowered = self.lower_arguments(elems);
                Rvalue::ArrayLit {
                    elem_ty: *elem_ty,
                    elems: lowered,
                }
            }
            HExprKind::Tuple { elems } => {
                let lowered = self.lower_arguments(elems);
                Rvalue::Tuple {
                    ty: e.ty,
                    elems: lowered,
                }
            }
            HExprKind::JsCall {
                callee,
                target,
                via,
                method,
                args,
            } => {
                let arguments_have_effects = writes_arguments(args, self.interner);
                let method_effects = method
                    .as_deref()
                    .map_or(Writes::None, |expr| writes(expr, self.interner));
                let target = self.sequenced_operand(
                    target,
                    arguments_have_effects.max(method_effects).max(
                        via.as_deref()
                            .map_or(Writes::None, |expr| writes(expr, self.interner)),
                    ),
                );
                let via = via
                    .as_ref()
                    .map(|v| self.sequenced_operand(v, arguments_have_effects.max(method_effects)));
                let method = method
                    .as_ref()
                    .map(|m| self.sequenced_operand(m, arguments_have_effects));
                let args = self
                    .lower_arguments(args)
                    .into_iter()
                    .zip(args.iter().map(|a| a.ty))
                    .collect();
                Rvalue::JsCall {
                    callee: self.lower_callee(callee),
                    target,
                    via,
                    method,
                    args,
                }
            }
            HExprKind::Cast(inner) => {
                let from = inner.ty;
                Rvalue::Cast(self.lower_operand(inner), from, e.ty)
            }
            HExprKind::Downcast(inner) => {
                let from = inner.ty;
                let value = Operand::Copy(Place::Local(self.operand_into_local(inner)));
                let matches = self.b.new_temp(self.interner.bool());
                self.b
                    .assign(Place::Local(matches), Rvalue::IsType(value.clone(), e.ty));
                let ok = self.b.new_block();
                let fail = self.b.new_block();
                self.b.terminate(Terminator::If {
                    cond: Operand::Copy(Place::Local(matches)),
                    then_blk: ok,
                    else_blk: fail,
                });
                self.b.switch_to(fail);
                self.b.push(Statement::Panic(Operand::Const(Const::Str(
                    crate::backend::shared::panic_msgs::INVALID_CAST.to_string(),
                ))));
                self.b.terminate(Terminator::Unreachable);
                self.b.switch_to(ok);
                Rvalue::Cast(value, from, e.ty)
            }
            // `await` as an rvalue routes through `lower_operand`, which suspends in a coroutine
            // (materializing the awaited result into a temp) or unwraps to the inner future otherwise.
            HExprKind::Await(_) => Rvalue::Use(self.lower_operand(e)),
            // Already-operand-shaped or short-circuiting forms: go through `lower_operand`.
            _ => Rvalue::Use(self.lower_operand(e)),
        }
    }

    fn lower_is_type(
        &mut self,
        value: &HExpr,
        target: TypeId,
        binding: Option<LocalId>,
        static_result: Option<bool>,
    ) -> Rvalue {
        let binding = binding.map(|id| {
            let local = self.b.new_temp(target);
            self.locals.insert(id.0, local);
            Place::Local(local)
        });
        if let Some(matches) = static_result {
            if matches && let Some(binding) = binding {
                let value = self.lower_rvalue(value);
                self.b.assign(binding, value);
            } else {
                self.lower_operand(value);
            }
            return Rvalue::Use(Operand::Const(Const::Bool(matches)));
        }
        let value_ty = value.ty;
        let value = self.lower_operand(value);
        let Some(binding) = binding else {
            return Rvalue::IsType(value, target);
        };
        let matched = self.b.new_temp(self.interner.bool());
        self.b
            .assign(Place::Local(matched), Rvalue::IsType(value.clone(), target));
        let result = Operand::Copy(Place::Local(matched));
        let bind = self.b.new_block();
        let after = self.b.new_block();
        self.b.terminate(Terminator::If {
            cond: result.clone(),
            then_blk: bind,
            else_blk: after,
        });
        self.b.switch_to(bind);
        self.b
            .assign(binding, Rvalue::Cast(value, value_ty, target));
        self.b.terminate(Terminator::Goto(after));
        self.b.switch_to(after);
        Rvalue::Use(result)
    }

    pub(super) fn operand_into_local(&mut self, e: &HExpr) -> Local {
        let operand = self.lower_operand(e);
        self.materialize_local(operand, e.ty)
    }

    fn index_operands(&mut self, array: &HExpr, index: &HExpr) -> (Local, Operand) {
        let base = self.sequenced_operand(array, writes(index, self.interner));
        let base = self.materialize_local(base, array.ty);
        (base, self.lower_operand(index))
    }

    fn materialize_local(&mut self, operand: Operand, ty: TypeId) -> Local {
        match operand {
            Operand::Copy(Place::Local(l)) => l,
            other => {
                let t = self.b.new_temp(ty);
                self.b.assign(Place::Local(t), Rvalue::Use(other));
                t
            }
        }
    }

    /// Lowers `e.await` (in a coroutine) to a suspend point: the future `e` is evaluated in the
    /// current block, which ends with a [`Terminator::Await`] parking the task; lowering continues in
    /// a fresh `resume` block where the settled result is bound to `dest`. Returns the `dest` read, so
    /// callers see `e.await` as an ordinary value — hence awaits compose in any sub-expression.
    fn lower_await(&mut self, await_expr: &HExpr) -> Operand {
        let HExprKind::Await(inner) = &await_expr.kind else {
            unreachable!("lower_await on non-await expression");
        };
        let future = self.lower_operand(inner);
        let dest = self.b.new_temp(await_expr.ty);
        let resume = self.b.new_block();
        self.b.terminate(Terminator::Await {
            future,
            dest: Some(dest),
            resume,
        });
        self.b.switch_to(resume);
        Operand::Copy(Place::Local(dest))
    }

    pub(super) fn lower_callee(&self, callee: &dream_hir::Callee) -> super::super::Callee {
        super::super::Callee {
            borrowed_result: false,
            def: callee.def,
            args: callee.instance.clone(),
            ret: callee.ret,
            take_params: callee.take_params.clone(),
        }
    }

    /// `a && b` / `a || b`: evaluate `b` only on the deciding branch, joining into one bool temp.
    fn lower_short_circuit(&mut self, e: &HExpr) -> Operand {
        let (op, lhs, rhs) = match &e.kind {
            HExprKind::Binary { op, lhs, rhs, .. } => (*op, lhs, rhs),
            _ => unreachable!("lower_short_circuit on non-binary"),
        };
        let result = self.b.new_temp(e.ty);
        let l = self.lower_operand(lhs);

        let rhs_blk = self.b.new_block();
        let short_blk = self.b.new_block();
        let join = self.b.new_block();

        // `&&`: if lhs then evaluate rhs else result=false. `||`: if lhs then result=true else rhs.
        let (then_blk, else_blk) = if op == super::super::BinOp::And {
            (rhs_blk, short_blk)
        } else {
            (short_blk, rhs_blk)
        };
        self.b.terminate(Terminator::If {
            cond: l,
            then_blk,
            else_blk,
        });

        self.b.switch_to(short_blk);
        let short_val = op == super::super::BinOp::Or;
        self.b.assign(
            Place::Local(result),
            Rvalue::Use(Operand::Const(Const::Bool(short_val))),
        );
        self.b.terminate(Terminator::Goto(join));

        self.b.switch_to(rhs_blk);
        let r = self.lower_operand(rhs);
        self.b.assign(Place::Local(result), Rvalue::Use(r));
        self.b.terminate(Terminator::Goto(join));

        self.b.switch_to(join);
        Operand::Copy(Place::Local(result))
    }

    fn lower_ternary(&mut self, e: &HExpr) -> Operand {
        let (cond, then_e, else_e) = match &e.kind {
            HExprKind::Ternary {
                cond,
                then_expr,
                else_expr,
            } => (cond, then_expr, else_expr),
            _ => unreachable!(),
        };
        let result = self.b.new_temp(e.ty);
        let c = self.lower_operand(cond);
        let then_blk = self.b.new_block();
        let else_blk = self.b.new_block();
        let join = self.b.new_block();
        self.b.terminate(Terminator::If {
            cond: c,
            then_blk,
            else_blk,
        });

        self.b.switch_to(then_blk);
        let tv = self.lower_operand(then_e);
        self.b.assign(Place::Local(result), Rvalue::Use(tv));
        self.b.terminate(Terminator::Goto(join));

        self.b.switch_to(else_blk);
        let ev = self.lower_operand(else_e);
        self.b.assign(Place::Local(result), Rvalue::Use(ev));
        self.b.terminate(Terminator::Goto(join));

        self.b.switch_to(join);
        Operand::Copy(Place::Local(result))
    }

    pub(super) fn lower_place(&mut self, place: &HPlace) -> Place {
        match place {
            HPlace::Local(l) => Place::Local(self.mir_local(*l)),
            HPlace::Global(g) => Place::Global(super::super::Global(g.0)),
            HPlace::Field { obj, field } => {
                let base = self.operand_into_local(obj);
                Place::Field {
                    base,
                    field: *field,
                }
            }
            HPlace::Index { array, index } => {
                let (base, idx) = self.index_operands(array, index);
                Place::index(base, idx)
            }
        }
    }

    /// True when `to_string()` on this type matches signed i32 decimal formatting. `uint` does
    /// not: values above `int.max` would print negative through `dream_concat_str_int_str`.
    fn is_i32_tostring_ty(&self, ty: TypeId) -> bool {
        matches!(
            self.interner.kind(ty),
            TyKind::Prim(
                PrimTy::Int | PrimTy::Byte | PrimTy::SByte | PrimTy::Short | PrimTy::UShort
            )
        )
    }

    /// Fuse `"…" + int.to_string() [+ "…"]` into one alloc; otherwise flatten nested `+`.
    fn lower_concat(&mut self, a: &HExpr, b: &HExpr) -> Rvalue {
        // `"pref" + x.to_string() + "suf"`
        if let HExprKind::Concat(x, y) = &a.kind
            && let HExprKind::ToString(inner) = &y.kind
            && self.is_i32_tostring_ty(inner.ty)
            && matches!(x.kind, HExprKind::StringLit(_))
            && matches!(b.kind, HExprKind::StringLit(_))
        {
            return Rvalue::ConcatInt {
                prefix: self.lower_operand(x),
                value: self.lower_operand(inner),
                suffix: self.lower_operand(b),
            };
        }
        // `"pref" + x.to_string()`
        if let HExprKind::ToString(inner) = &b.kind
            && self.is_i32_tostring_ty(inner.ty)
            && matches!(a.kind, HExprKind::StringLit(_))
        {
            return Rvalue::ConcatInt {
                prefix: self.lower_operand(a),
                value: self.lower_operand(inner),
                suffix: Operand::Const(Const::Str(String::new())),
            };
        }
        let parts = match (&a.kind, &b.kind) {
            (HExprKind::Concat(x, y), _) => self.lower_arguments([x.as_ref(), y.as_ref(), b]),
            (_, HExprKind::Concat(x, y)) => self.lower_arguments([a, x.as_ref(), y.as_ref()]),
            _ => self.lower_arguments([a, b]),
        };
        Rvalue::Concat(parts)
    }
}
