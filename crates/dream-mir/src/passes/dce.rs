//! Dead-code elimination: drops blocks unreachable from entry, removes assignments to locals that
//! are never read (when the RHS is side-effect free), and strips `Nop`s. Runs to a fixpoint via the
//! pass manager (one removal can expose another).

use super::MirPass;
use crate::{BlockId, Const, Local, MirFunction, Operand, Place, Rvalue, Statement, Terminator};
use dream_types::TypeInterner;
use indexmap::IndexSet as HashSet;

pub struct Dce;

impl MirPass for Dce {
    fn preserves(&self) -> crate::passes::PreservedAnalyses {
        crate::passes::PreservedAnalyses::None
    }

    fn name(&self) -> &'static str {
        "dce"
    }

    fn transform(
        &self,
        func: &mut MirFunction,
        _interner: &TypeInterner,
        _layouts: &dream_hir::LayoutTable,
        _analyses: &mut crate::passes::FunctionAnalyses,
    ) -> bool {
        let mut changed = drop_unreachable_blocks(func);
        changed |= remove_dead_assignments(func);
        changed
    }
}

fn drop_unreachable_blocks(func: &mut MirFunction) -> bool {
    let reachable = reachable_blocks(func);
    let mut changed = false;
    for (i, block) in func.blocks.iter_mut().enumerate() {
        let already_empty =
            block.stmts.is_empty() && matches!(block.terminator, Terminator::Unreachable);
        if !reachable.contains(&BlockId(i as u32)) && !already_empty {
            block.stmts.clear();
            block.terminator = Terminator::Unreachable;
            changed = true;
        }
    }
    changed
}

fn reachable_blocks(func: &MirFunction) -> HashSet<BlockId> {
    let mut seen = HashSet::new();
    let mut stack = vec![func.entry];
    while let Some(b) = stack.pop() {
        if !seen.insert(b) {
            continue;
        }
        for s in func.block(b).terminator.successors() {
            stack.push(s);
        }
    }
    seen
}

fn remove_dead_assignments(func: &mut MirFunction) -> bool {
    let read = collect_read_locals(func);
    let mut changed = false;
    for block in &mut func.blocks {
        let before = block.stmts.len();
        block.stmts.retain(|stmt| match stmt {
            Statement::Nop => false,
            // A self-copy `x = x` is always dead (produced by CSE/copy-prop collapsing a redundant
            // expression into its own source).
            Statement::Assign(Place::Local(d), Rvalue::Use(Operand::Copy(Place::Local(s))))
                if d == s =>
            {
                false
            }
            Statement::Assign(Place::Local(d), rvalue) => read.contains(d) || !is_pure(rvalue),
            _ => true,
        });
        if block.stmts.len() != before {
            changed = true;
        }
    }
    changed
}

/// An rvalue with no observable effect beyond producing its value; safe to drop if the result is
/// unused. Calls and allocations are conservatively impure, as are checked arithmetic, string reads
/// not proven in range, and a division whose divisor is not a known non-zero constant, since all
/// of them can panic.
pub(crate) fn is_pure(rvalue: &Rvalue) -> bool {
    if matches!(
        rvalue,
        Rvalue::Use(Operand::Copy(Place::Index {
            unchecked: false,
            ..
        }))
    ) {
        return false;
    }
    if let Rvalue::Binary(crate::BinOp::Div | crate::BinOp::Rem, _, divisor) = rvalue {
        return matches!(
            divisor,
            Operand::Const(Const::Int(v) | Const::Long(v)) if *v != 0
        ) || matches!(
            divisor,
            Operand::Const(Const::Float(_) | Const::F32(_) | Const::F16(_))
        );
    }
    matches!(
        rvalue,
        Rvalue::Use(_)
            | Rvalue::Select { .. }
            | Rvalue::Binary(..)
            | Rvalue::Unary(..)
            | Rvalue::ArrayLen(_)
            | Rvalue::StrLen(_)
            | Rvalue::StrByteSize(_)
            | Rvalue::CharAt(_, _, true)
            | Rvalue::ByteAt(_, _, true)
            | Rvalue::StrBytes(_)
            | Rvalue::LoadU8(_, _, None)
            | Rvalue::LoadU16(_, _, None)
            | Rvalue::Concat(..)
            | Rvalue::ConcatInt { .. }
            | Rvalue::EnumName { .. }
            | Rvalue::HashCode(_)
            | Rvalue::ToString(_)
            | Rvalue::Cast(..)
            | Rvalue::IsType(..)
            | Rvalue::TypeName(..)
            | Rvalue::Discriminant { .. }
            | Rvalue::UnionField { .. }
            | Rvalue::FuncRef(_)
            | Rvalue::Zero(_)
    )
}

fn collect_read_locals(func: &MirFunction) -> HashSet<Local> {
    let mut read = HashSet::new();
    for block in &func.blocks {
        for stmt in &block.stmts {
            read_stmt(stmt, &mut read);
        }
        read_terminator(&block.terminator, &mut read);
    }
    read
}

fn read_stmt(stmt: &Statement, read: &mut HashSet<Local>) {
    match stmt {
        Statement::RawStore { address, value, .. } => {
            read_operand(address, read);
            read_operand(value, read);
        }
        Statement::Assign(place, rvalue) => {
            read_place_base(place, read);
            read_rvalue(rvalue, read);
        }
        Statement::Retain(o) | Statement::Release(o) | Statement::Panic(o) => read_operand(o, read),
        Statement::Call { args, .. } => args.iter().for_each(|a| read_operand(a, read)),
        Statement::JsCall {
            target,
            via,
            method,
            args,
            ..
        } => {
            read_operand(target, read);
            if let Some(v) = via {
                read_operand(v, read);
            }
            if let Some(m) = method {
                read_operand(m, read);
            }
            args.iter().for_each(|(a, _)| read_operand(a, read));
        }
        Statement::InterfaceCall { receiver, args, .. } => {
            read_operand(receiver, read);
            args.iter().for_each(|a| read_operand(a, read));
        }
        Statement::IndirectCall { target, args, .. } => {
            read_operand(target, read);
            args.iter().for_each(|a| read_operand(a, read));
        }
        Statement::Print { arg, .. } => read_operand(arg, read),
        Statement::ForceFree(o) => read_operand(o, read),
        Statement::ValueDrop(l) | Statement::ValueRetain(l) | Statement::ValueKill(l) => {
            read.insert(*l);
        }
        Statement::ArrayElemsCopy {
            dst,
            dst_off,
            src,
            src_off,
            count,
            ..
        } => {
            read_operand(dst, read);
            read_operand(dst_off, read);
            read_operand(src, read);
            read_operand(src_off, read);
            read_operand(count, read);
        }
        Statement::ArraySlotSwap {
            array,
            left,
            other_array,
            right,
            ..
        } => {
            read_operand(array, read);
            read_operand(other_array, read);
            read_operand(left, read);
            read_operand(right, read);
        }
        Statement::ArrayElemsFill {
            dst,
            dst_off,
            count,
            ..
        } => {
            read_operand(dst, read);
            read_operand(dst_off, read);
            read_operand(count, read);
        }
        Statement::LockAcquire(o) | Statement::LockRelease(o) | Statement::DeferLeave(o) => {
            read_operand(o, read)
        }
        Statement::DeferEnter | Statement::RegionEnter | Statement::RegionLeave => {}
        Statement::SimdV128 {
            dest,
            lhs,
            rhs,
            index,
            splat_rhs,
            ..
        } => {
            read_operand(dest, read);
            read_operand(lhs, read);
            read_operand(rhs, read);
            read_operand(index, read);
            if let Some(s) = splat_rhs {
                read_operand(s, read);
            }
        }
        Statement::Nop | Statement::DebugLine(_) | Statement::SourceLine(_) => {}
    }
}

/// For a destination place, only the base/index of a projected place is *read* (the local being
/// projected must be live); a bare `Local` destination is a pure write.
fn read_place_base(place: &Place, read: &mut HashSet<Local>) {
    match place {
        Place::Field { base, .. } => {
            read.insert(*base);
        }
        Place::Index { base, index, .. } => {
            read.insert(*base);
            read_operand(index, read);
        }
        Place::Deref { ptr, .. } => {
            read.insert(*ptr);
        }
        Place::Local(_) | Place::Global(_) => {}
    }
}

fn read_rvalue(rvalue: &Rvalue, read: &mut HashSet<Local>) {
    match rvalue {
        Rvalue::Move { src, .. } => {
            read.insert(*src);
        }
        Rvalue::Select {
            cond,
            then_val,
            else_val,
        } => {
            read_operand(cond, read);
            read_operand(then_val, read);
            read_operand(else_val, read);
        }
        Rvalue::RawLoad { address: o, .. }
        | Rvalue::ObservedLoad(o)
        | Rvalue::Use(o)
        | Rvalue::ArrayLen(o)
        | Rvalue::StrLen(o)
        | Rvalue::StrByteSize(o)
        | Rvalue::StrBytes(o)
        | Rvalue::Cast(o, _, _)
        | Rvalue::IsType(o, _)
        | Rvalue::TypeName(o)
        | Rvalue::Discriminant { base: o, .. }
        | Rvalue::HashCode(o)
        | Rvalue::ToString(o)
        | Rvalue::UnionField { base: o, .. } => read_operand(o, read),
        Rvalue::Binary(_, a, b)
        | Rvalue::CheckedBinary(_, a, b)
        | Rvalue::CharAt(a, b, _)
        | Rvalue::ByteAt(a, b, _) => {
            read_operand(a, read);
            read_operand(b, read);
        }
        Rvalue::LoadU8(a, b, n) | Rvalue::LoadU16(a, b, n) => {
            read_operand(a, read);
            read_operand(b, read);
            if let Some(n) = n {
                read_operand(n, read);
            }
        }
        Rvalue::Concat(parts) => {
            for p in parts {
                read_operand(p, read);
            }
        }
        Rvalue::ConcatInt {
            prefix,
            value,
            suffix,
        } => {
            read_operand(prefix, read);
            read_operand(value, read);
            read_operand(suffix, read);
        }
        Rvalue::EnumName { value, .. } => read_operand(value, read),
        Rvalue::ArrayNew { len, .. } => read_operand(len, read),
        Rvalue::ToBytes { value: o, .. } | Rvalue::FromBytes { bytes: o, .. } => {
            read_operand(o, read)
        }
        Rvalue::ArraySlotTake { array, index, .. } => {
            read_operand(array, read);
            read_operand(index, read);
        }
        Rvalue::ArrayRealloc { array, new_len, .. } => {
            read_operand(array, read);
            read_operand(new_len, read);
        }
        Rvalue::Unary(_, a) | Rvalue::CheckedNeg(a) => read_operand(a, read),
        Rvalue::Call { args, .. }
        | Rvalue::New { args, .. }
        | Rvalue::UnionNew { args, .. }
        | Rvalue::ArrayLit { elems: args, .. }
        | Rvalue::Tuple { elems: args, .. } => args.iter().for_each(|a| read_operand(a, read)),
        Rvalue::IndirectCall { target, args, .. } => {
            read_operand(target, read);
            args.iter().for_each(|a| read_operand(a, read));
        }
        Rvalue::InterfaceCall { receiver, args, .. } => {
            read_operand(receiver, read);
            args.iter().for_each(|a| read_operand(a, read));
        }
        Rvalue::JsCall {
            target,
            via,
            method,
            args,
            ..
        } => {
            read_operand(target, read);
            if let Some(v) = via {
                read_operand(v, read);
            }
            if let Some(m) = method {
                read_operand(m, read);
            }
            args.iter().for_each(|(a, _)| read_operand(a, read));
        }
        Rvalue::Zero(_) | Rvalue::FuncRef(_) => {}
    }
}

fn read_terminator(t: &Terminator, read: &mut HashSet<Local>) {
    match t {
        Terminator::If { cond, .. } => read_operand(cond, read),
        Terminator::Switch { value, .. } => read_operand(value, read),
        Terminator::Return(Some(o)) => read_operand(o, read),
        Terminator::AsyncComplete(Some(o)) => read_operand(o, read),
        Terminator::TailCall { args, .. } => args.iter().for_each(|a| read_operand(a, read)),
        _ => {}
    }
}

fn read_operand(op: &Operand, read: &mut HashSet<Local>) {
    if let Operand::Copy(place) = op {
        match place {
            Place::Local(l) => {
                read.insert(*l);
            }
            Place::Field { base, .. } => {
                read.insert(*base);
            }
            Place::Index { base, index, .. } => {
                read.insert(*base);
                read_operand(index, read);
            }
            Place::Deref { ptr, .. } => {
                read.insert(*ptr);
            }
            Place::Global(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build::FunctionBuilder;
    use crate::{Const, Rvalue, Terminator};

    #[test]
    fn removes_unused_pure_assignment() {
        let i = TypeInterner::new();
        let mut b = FunctionBuilder::new("f", i.int());
        let dead = b.new_temp(i.int());
        b.assign(
            Place::Local(dead),
            Rvalue::Use(Operand::Const(Const::Int(99))),
        );
        b.terminate(Terminator::Return(Some(Operand::Const(Const::Int(0)))));
        let mut func = b.finish();
        assert!(Dce.run(&mut func, &i));
        assert!(
            func.blocks[0].stmts.is_empty(),
            "dead assignment should be removed"
        );
    }
}
