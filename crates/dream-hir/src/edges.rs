//! HIR call-edge recovery. The analyzer uses these edges to decide which library bodies are
//! reachable before it analyzes them. MIR uses them for `async` functions, whose MIR body is a stub
//! rebuilt from the preserved HIR during the coroutine transform, so its block walk cannot see the
//! calls they make.

use dream_types::{DefId, TypeId};

type FnKey = (DefId, Vec<TypeId>);

/// The edges (call targets, live types) and string literals discovered in an HIR body.
#[derive(Default)]
pub struct HirEdges {
    pub callees: Vec<FnKey>,
    pub types: Vec<TypeId>,
    /// The type of every expression, a superset of the types MIR temporaries take.
    pub expr_types: Vec<TypeId>,
    pub strings: Vec<String>,
    /// `(iface_id, method_slot)` of every interface call, so reachability can keep the concrete
    /// implementations dispatched through it.
    pub iface_calls: Vec<(usize, usize)>,
    /// First-class function values (`Binding::Func` / `Rvalue::FuncRef`), distinct from call
    /// targets — only these need a `$__ft` slot.
    pub funcrefs: Vec<FnKey>,
    pub to_string: Vec<TypeId>,
    pub hash_code: Vec<TypeId>,
}

pub fn hir_body_edges(body: &[crate::HStmt], out: &mut HirEdges) {
    for stmt in body {
        hir_stmt_edges(stmt, out);
    }
}

fn hir_stmt_edges(stmt: &crate::HStmt, out: &mut HirEdges) {
    use crate::{HPlace, HStmt};
    match stmt {
        HStmt::Let { value, .. } | HStmt::Expr(value) | HStmt::Await { future: value, .. } => {
            hir_expr_edges(value, out)
        }
        HStmt::Assign { place, value } => {
            match place {
                HPlace::Field { obj, .. } => hir_expr_edges(obj, out),
                HPlace::Index { array, index } => {
                    hir_expr_edges(array, out);
                    hir_expr_edges(index, out);
                }
                HPlace::Local(_) | HPlace::Global(_) => {}
            }
            hir_expr_edges(value, out);
        }
        HStmt::Return(e) => {
            if let Some(e) = e {
                hir_expr_edges(e, out);
            }
        }
        HStmt::If {
            cond,
            then_branch,
            else_branch,
        } => {
            hir_expr_edges(cond, out);
            hir_body_edges(then_branch, out);
            hir_body_edges(else_branch, out);
        }
        HStmt::While { cond, body, .. } | HStmt::DoWhile { cond, body, .. } => {
            hir_expr_edges(cond, out);
            hir_body_edges(body, out);
        }
        HStmt::Lock { target, body }
        | HStmt::Cleanup {
            cleanup: target,
            body,
        } => {
            hir_expr_edges(target, out);
            hir_body_edges(body, out);
        }
        HStmt::Defer { budget, body } => {
            if let Some(q) = budget {
                hir_expr_edges(q, out);
            }
            hir_body_edges(body, out);
        }
        HStmt::For {
            init,
            cond,
            step,
            body,
            ..
        } => {
            hir_body_edges(init, out);
            hir_expr_edges(cond, out);
            hir_body_edges(step, out);
            hir_body_edges(body, out);
        }
        HStmt::Foreach { iterable, body, .. } => {
            hir_expr_edges(iterable, out);
            hir_body_edges(body, out);
        }
        HStmt::Switch {
            scrutinee,
            arms,
            default,
        } => {
            hir_expr_edges(scrutinee, out);
            for arm in arms {
                if let crate::HPattern::Const(e) = &arm.pattern {
                    hir_expr_edges(e, out);
                }
                hir_body_edges(&arm.body, out);
            }
            hir_body_edges(default, out);
        }
        HStmt::Break(_) | HStmt::Continue(_) | HStmt::DebugLine(_) | HStmt::SourceLine(_) => {}
    }
}

pub fn hir_expr_edges(e: &crate::HExpr, out: &mut HirEdges) {
    use crate::HExprKind as K;
    out.expr_types.push(e.ty);
    match &e.kind {
        K::RawLoad(address) => hir_expr_edges(address, out),
        K::RawStore { address, value } => {
            hir_expr_edges(address, out);
            hir_expr_edges(value, out);
        }
        K::Call { callee, args } => {
            out.callees.push((callee.def, callee.instance.clone()));
            for a in args {
                hir_expr_edges(a, out);
            }
        }
        K::MethodCall {
            receiver,
            callee,
            args,
        } => {
            out.callees.push((callee.def, callee.instance.clone()));
            hir_expr_edges(receiver, out);
            for a in args {
                hir_expr_edges(a, out);
            }
        }
        K::IndirectCall {
            target, args, env, ..
        } => {
            hir_expr_edges(target, out);
            for a in args {
                hir_expr_edges(a, out);
            }
            hir_expr_edges(env, out);
        }
        K::InterfaceCall {
            receiver,
            iface_id,
            method_slot,
            args,
            ..
        } => {
            out.iface_calls.push((*iface_id, *method_slot));
            hir_expr_edges(receiver, out);
            for a in args {
                hir_expr_edges(a, out);
            }
        }
        K::New {
            ctor,
            args,
            field_inits,
            ..
        } => {
            if let Some(c) = ctor {
                out.callees.push((*c, vec![]));
            }
            out.types.push(e.ty);
            for a in args
                .iter()
                .chain(field_inits.iter().map(|(_, value)| value))
            {
                hir_expr_edges(a, out);
            }
        }
        K::UnionNew { args, .. } => {
            out.types.push(e.ty);
            for a in args {
                hir_expr_edges(a, out);
            }
        }
        K::Binary { lhs, rhs, .. } | K::Concat(lhs, rhs) => {
            hir_expr_edges(lhs, out);
            hir_expr_edges(rhs, out);
        }
        K::Sequence {
            before,
            value,
            after,
            ..
        } => {
            hir_body_edges(before, out);
            hir_expr_edges(value, out);
            hir_body_edges(after, out);
        }
        K::CharAt(a, b, _) | K::ByteAt(a, b) | K::Index { array: a, index: b } => {
            hir_expr_edges(a, out);
            hir_expr_edges(b, out);
        }
        K::Unary { operand: x, .. }
        | K::Field { obj: x, .. }
        | K::ArrayLen(x)
        | K::StrLen(x)
        | K::StrByteSize(x)
        | K::EnumName { value: x, .. }
        | K::ArrayNew { len: x, .. }
        | K::ToBytes(x)
        | K::FromBytes(x)
        | K::WireEncode(x)
        | K::WireDecode(x)
        | K::Await(x)
        | K::Discriminant(x)
        | K::UnionField { base: x, .. }
        | K::TypeName { value: x }
        | K::ForceFree(x)
        | K::Cast(x)
        | K::Downcast(x) => hir_expr_edges(x, out),
        K::IsType { value, target, .. } => {
            out.types.push(*target);
            hir_expr_edges(value, out);
        }
        K::HashCode(x) => {
            out.hash_code.push(x.ty);
            hir_expr_edges(x, out);
        }
        K::ToString(x) | K::Print { arg: x, .. } => {
            out.to_string.push(x.ty);
            hir_expr_edges(x, out);
        }
        K::ArraySlotTake { array, index, .. } => {
            hir_expr_edges(array, out);
            hir_expr_edges(index, out);
        }
        K::ArrayRealloc { array, new_len, .. } => {
            hir_expr_edges(array, out);
            hir_expr_edges(new_len, out);
        }
        K::ArrayGetUnchecked { array, index } => {
            hir_expr_edges(array, out);
            hir_expr_edges(index, out);
        }
        K::ArraySetUnchecked {
            array,
            index,
            value,
        } => {
            hir_expr_edges(array, out);
            hir_expr_edges(index, out);
            hir_expr_edges(value, out);
        }
        K::ArrayElemsCopy {
            dst,
            dst_off,
            src,
            src_off,
            count,
            ..
        } => {
            hir_expr_edges(dst, out);
            hir_expr_edges(dst_off, out);
            hir_expr_edges(src, out);
            hir_expr_edges(src_off, out);
            hir_expr_edges(count, out);
        }
        K::ArraySlotSwap {
            array,
            left,
            other_array,
            right,
            ..
        } => {
            hir_expr_edges(array, out);
            hir_expr_edges(left, out);
            hir_expr_edges(other_array, out);
            hir_expr_edges(right, out);
        }
        K::ArrayElemsFill {
            dst,
            dst_off,
            count,
            ..
        } => {
            hir_expr_edges(dst, out);
            hir_expr_edges(dst_off, out);
            hir_expr_edges(count, out);
        }
        K::ArrayLit { elems, .. } | K::Tuple { elems } => {
            for el in elems {
                hir_expr_edges(el, out);
            }
        }
        K::Ternary {
            cond,
            then_expr,
            else_expr,
        } => {
            hir_expr_edges(cond, out);
            hir_expr_edges(then_expr, out);
            hir_expr_edges(else_expr, out);
        }
        K::JsCall {
            callee,
            target,
            via,
            method,
            args,
        } => {
            out.callees.push((callee.def, callee.instance.clone()));
            hir_expr_edges(target, out);
            if let Some(v) = via {
                hir_expr_edges(v, out);
            }
            if let Some(m) = method {
                hir_expr_edges(m, out);
            }
            for a in args {
                hir_expr_edges(a, out);
            }
        }
        K::StringLit(s) => out.strings.push(s.clone()),
        // Taking a function as a first-class value (e.g. `Task.spawn(shout)` or passing `foo` to a
        // `fun(...)` parameter) lowers to `Var(Binding::Func(callee))`. In a *sync* body the MIR
        // walk keeps it alive via `Rvalue::FuncRef`, but an `async` body's reachability comes only
        // from these HIR edges, so record the callee here or it would be pruned and its funcref
        // slot would be missing from the function table.
        K::Var(crate::Binding::Func(callee)) => {
            let key = (callee.def, callee.instance.clone());
            out.callees.push(key.clone());
            out.funcrefs.push(key);
        }
        K::IntLit(_)
        | K::SizeOf(_)
        | K::AlignOf(_)
        | K::FloatLit(_)
        | K::BoolLit(_)
        | K::CharLit(_)
        | K::Var(_)
        | K::Zero
        | K::EnumValue(_) => {}
    }
}
