//! HIR expression, statement, place, binding, and callee nodes.

use crate::module::{GlobalId, LocalId};
use crate::ops::{BinOp, Overflow, UnOp};
use dream_types::{DefId, TypeId};

/// A resolved reference to a variable or function.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Binding {
    Local(LocalId),
    Global(GlobalId),
    Func(Callee),
}

/// A fully resolved call target: the def, the monomorphization type-args (empty when non-generic),
/// and the concrete return type at this call site. The backend derives the emitted symbol from
/// `(def, instance)`, matching the instance function's own `(def, instance)`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Callee {
    pub def: DefId,
    pub instance: Vec<TypeId>,
    pub ret: TypeId,
    /// Per-argument `take` flags aligned with the callee's declared parameters (empty = none).
    pub take_params: Vec<bool>,
}

/// Structured statements. Control flow is preserved (lowered to a CFG only in MIR).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub enum HStmt {
    /// `let name: ty = value;`
    Let {
        local: LocalId,
        ty: TypeId,
        value: HExpr,
    },
    /// Assignment to a place (local/global/field/index).
    Assign {
        place: HPlace,
        value: HExpr,
    },
    /// An expression evaluated for its effect.
    Expr(HExpr),
    Return(Option<HExpr>),
    If {
        cond: HExpr,
        then_branch: Vec<HStmt>,
        else_branch: Vec<HStmt>,
    },
    While {
        cond: HExpr,
        body: Vec<HStmt>,
        /// Enclosing loop label (`outer: while ...`), targetable by `break`/`continue label`.
        label: Option<String>,
    },
    /// A `do { body } while (cond)` loop: the body runs once before the condition is first tested.
    DoWhile {
        cond: HExpr,
        body: Vec<HStmt>,
        label: Option<String>,
    },
    /// A counted/`for` loop with an explicit init/cond/step (already desugared from surface syntax
    /// far enough to carry typed parts). `init`/`step` are statement lists so debug line markers
    /// can sit ahead of the real header statement.
    For {
        init: Vec<HStmt>,
        cond: HExpr,
        step: Vec<HStmt>,
        body: Vec<HStmt>,
        label: Option<String>,
    },
    /// `foreach (elem in iterable)`: the iterable yields an array of `elem`'s type.
    Foreach {
        elem: LocalId,
        iterable: HExpr,
        body: Vec<HStmt>,
        label: Option<String>,
    },
    /// `lock (target) { body }`: mutual exclusion on `target` (an `@shared class` instance, type-
    /// checked in `src/semantics/analyzer/statements/lock.rs`), reentrant per calling thread. Lowered
    /// to acquire/release of the target's embedded lock word, released on every exit path out of
    /// `body` (fallthrough, `return`, `break`, `continue`) — see `src/mir/lower/control_flow.rs`'s
    /// `lower_lock`.
    Lock {
        target: HExpr,
        body: Vec<HStmt>,
    },
    /// Cleanup must run on every structured exit, but not when a coroutine merely suspends.
    Cleanup {
        body: Vec<HStmt>,
        cleanup: HExpr,
    },
    /// `defer { body }` / `defer(q) { body }`. `budget` is the `uint` drain cap; `None` means the
    /// default (one queue chunk).
    Defer {
        budget: Option<HExpr>,
        body: Vec<HStmt>,
    },
    /// A `switch` over a scrutinee (both the C-style and pattern-matching forms lower here). Each
    /// arm is a typed pattern + body; `default` runs when no arm matches.
    Switch {
        scrutinee: HExpr,
        arms: Vec<HArm>,
        default: Vec<HStmt>,
    },
    Break(Option<String>),
    Continue(Option<String>),
    /// `e.await;` at statement position. `settled` is the type the
    /// future resolves to; the result is discarded, but MIR still binds it so RC can release it.
    Await {
        future: HExpr,
        settled: TypeId,
    },
    /// A debug-info marker recording the 1-based source line of the *next* executable statement.
    /// Emitted only when the compiler runs with debug-info enabled; lowers to a `Statement::DebugLine`
    /// in MIR and, ultimately, a call to the host `dream_debug.line` hook. Carries no runtime value.
    DebugLine(u32),
    /// A compile-time-only marker recording the 1-based source line of the *next* executable
    /// statement, unconditionally (unlike [`HStmt::DebugLine`], which requires `-g`). Lowers to a
    /// `Statement::SourceLine` in MIR, which emits no code: the backend tracks it as the current
    /// line so a panic at that point reports a real `file:line`, at zero runtime cost.
    SourceLine(u32),
}

/// One arm of a `switch`.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct HArm {
    pub pattern: HPattern,
    pub body: Vec<HStmt>,
}

/// Switch patterns. Union-variant patterns bind their payload to fresh locals.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub enum HPattern {
    /// A constant value (enum member, integer, etc.).
    Const(HExpr),
    /// A union variant `Variant(bindings...)` of the union `def`.
    Variant {
        def: DefId,
        variant: usize,
        bindings: Vec<LocalId>,
    },
    /// `_` wildcard.
    Wildcard,
}

/// An assignable location.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub enum HPlace {
    Local(LocalId),
    Global(GlobalId),
    /// `obj.field` — `field` is the resolved field index in the struct layout.
    Field {
        obj: Box<HExpr>,
        field: usize,
    },
    /// `array[index]`.
    Index {
        array: Box<HExpr>,
        index: Box<HExpr>,
    },
}

/// A typed expression: `kind` is the shape, `ty` is its interned result type.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct HExpr {
    pub ty: TypeId,
    pub kind: HExprKind,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub enum HExprKind {
    IntLit(i64),
    /// Target-specific byte size of a resolved type, folded while lowering with the final layout.
    SizeOf(TypeId),
    AlignOf(TypeId),
    FloatLit(f64),
    BoolLit(bool),
    CharLit(char),
    StringLit(String),
    /// A resolved variable read.
    Var(Binding),
    /// Statement effects that must run at the expression's evaluation site.
    Sequence {
        before: Vec<HStmt>,
        value: Box<HExpr>,
        after: Vec<HStmt>,
        /// A ref argument passes the place itself to the callee.
        by_ref: bool,
    },
    Binary {
        op: BinOp,
        lhs: Box<HExpr>,
        rhs: Box<HExpr>,
        overflow: Overflow,
    },
    Unary {
        op: UnOp,
        operand: Box<HExpr>,
        overflow: Overflow,
    },
    /// A direct function call to a resolved callee.
    Call {
        callee: Callee,
        args: Vec<HExpr>,
    },
    /// A method call `obj.method(args)`; resolved to a callee plus the receiver.
    MethodCall {
        receiver: Box<HExpr>,
        callee: Callee,
        args: Vec<HExpr>,
    },
    /// An indirect call through a raw function-table index (`target` is always `int`-typed).
    /// `sig` is the interned `fun(...): ret` shape used for the `call_indirect` type immediate —
    /// kept separate from `target` so the funcidx is never mis-typed as a reference `fun` value
    /// (which would make ARC release a table index as if it were a funcbox).
    IndirectCall {
        target: Box<HExpr>,
        env_slot: GlobalId,
        env: Box<HExpr>,
        sig: TypeId,
        args: Vec<HExpr>,
    },
    /// A dynamically-dispatched interface method call `receiver.method(args)` where `receiver`'s
    /// static type is an interface. Dispatch happens at runtime through the receiver's concrete
    /// tag (tag-indexed itable + `call_indirect`); `iface_id` is the interface's stable id,
    /// `method_slot` the method's local index within that interface, and `sig` the interned
    /// function type `fun(this, params...): ret` used for the indirect call.
    InterfaceCall {
        receiver: Box<HExpr>,
        #[serde(with = "crate::module::interface_index")]
        iface_id: usize,
        method_slot: usize,
        sig: TypeId,
        args: Vec<HExpr>,
    },
    /// Constructor `Type(args)`; `instance` records the monomorphization type-args when generic.
    /// When `ctor` is `Some`, `args` are the user `constructor(){}`'s arguments (the backend
    /// allocates, then calls that constructor with `this` + args); when `None`, the implicit zero-arg
    /// default constructor takes no args, every field starts zeroed, and `field_inits` then stores
    /// a default value into each field whose zero is not a value of its type.
    New {
        def: DefId,
        instance: Vec<TypeId>,
        ctor: Option<DefId>,
        args: Vec<HExpr>,
        /// Per-argument `take` flags from the constructor's declaration (empty = none). A `borrow`
        /// constructor parameter retains inside the constructor body, so the call site must not.
        take_params: Vec<bool>,
        /// `(field index, default value)` stored right after allocation; empty when `ctor` is set.
        field_inits: Vec<(usize, HExpr)>,
    },
    /// Union variant construction `Union.Variant(args)`.
    UnionNew {
        def: DefId,
        variant: usize,
        args: Vec<HExpr>,
    },
    /// `obj.field` read; `field` is the resolved field index.
    Field {
        obj: Box<HExpr>,
        field: usize,
    },
    /// `array[index]` read.
    Index {
        array: Box<HExpr>,
        index: Box<HExpr>,
    },
    /// `array.len()` — the length word stored at the array's data pointer.
    ArrayLen(Box<HExpr>),
    /// `string.len()` — a runtime `$str_scalar_len` call (UTF-16 code-unit count).
    StrLen(Box<HExpr>),
    /// `string.byte_size()` — a runtime `$str_byte_size` call (`unit_len * 2`).
    StrByteSize(Box<HExpr>),
    /// UTF-16 unit read; the final flag is true only for trusted, prevalidated ranges.
    CharAt(Box<HExpr>, Box<HExpr>, bool),
    /// `string.byte_at(i)` — a runtime `$byte_at` read: `.0` is the string, `.1` the byte index.
    ByteAt(Box<HExpr>, Box<HExpr>),
    /// The object-protocol `x.hash_code()` (typed `int`) with no user override: dispatches on the
    /// receiver's static type to the matching hash helper.
    HashCode(Box<HExpr>),
    /// The object-protocol `x.to_string()` (typed `string`) with no user override: dispatches on the
    /// receiver's static type to the matching `$*_to_string` helper.
    ToString(Box<HExpr>),
    /// String concatenation `a + b` (both operands already string-typed, non-string operands wrapped
    /// in [`HExprKind::ToString`]): joins the two via the runtime `$concat_strings`.
    Concat(Box<HExpr>, Box<HExpr>),
    /// A C-style enum's `to_string()` — maps the operand's discriminant to its interned variant-name
    /// string. `arms` is `(discriminant, variant name)` for every member; an unmatched value yields `""`.
    EnumName {
        value: Box<HExpr>,
        arms: Vec<(i64, String)>,
    },
    /// `Buffer.alloc<T>(len)` — a zero-initialized `T[]` of a runtime length. `elem_ty` is the element
    /// type; `len` the element count. `closure_env` marks a multi-capture closure environment, which
    /// is tagged so its last release drops the captured cells instead of shallow-freeing.
    ArrayNew {
        elem_ty: TypeId,
        len: Box<HExpr>,
        closure_env: bool,
    },
    /// Internal storage initialization with the same layout semantics as a zeroed array slot.
    Zero,
    ArrayLit {
        elem_ty: TypeId,
        elems: Vec<HExpr>,
    },
    /// Positional tuple literal `(e0, e1, …)`. Lowered like a value-struct aggregate (inline frame
    /// + per-field stores); the node's type is `TyKind::Tuple`.
    Tuple {
        elems: Vec<HExpr>,
    },
    /// `Bytes.of<T>(v)` — raw-copy the blittable value `.0`'s bytes into a fresh `byte[]`. The
    /// operand's static type gives the byte count at codegen. Node type is `byte[]`.
    ToBytes(Box<HExpr>),
    /// `Bytes.to<T>(bytes)` — reconstruct a blittable value of the node's type from the `byte[]`
    /// buffer `.0`, copying its payload into a fresh block of `T`'s size.
    FromBytes(Box<HExpr>),
    /// `Bytes.to_wire<T>(v)` for a scalar or value-struct `T`: writes `.0`'s bytes straight into
    /// a fresh one-code-unit-per-byte `string`. Node type is `string`.
    WireEncode(Box<HExpr>),
    /// `Bytes.from_wire<T>(s)` for a scalar or value-struct `T`: reads the node's type back out
    /// of the wire string `.0` without an intermediate buffer.
    WireDecode(Box<HExpr>),
    /// Unmanaged memory access; the address grants neither ownership nor a lifetime.
    RawLoad(Box<HExpr>),
    RawStore {
        address: Box<HExpr>,
        value: Box<HExpr>,
    },
    /// `Buffer.realloc<T>(arr, new_len)` (`@unsafe`) — resizes `array`'s backing block in place via
    /// the allocator's `$realloc`, returning a `T[]` of `new_len` elements with the overlapping
    /// prefix preserved. `array` must have exactly one owner: the old value is never read again by
    /// safe code, but an alias would observe a stale/freed block. Node type is `T[]`.
    ArrayRealloc {
        elem_ty: TypeId,
        array: Box<HExpr>,
        new_len: Box<HExpr>,
    },
    /// Transfers a checked array slot's token to the result and zeroes the source.
    ArraySlotTake {
        elem_ty: TypeId,
        array: Box<HExpr>,
        index: Box<HExpr>,
    },
    /// `Buffer.elems_copy<T>(dst, dst_off, src, src_off, count)` (`@unsafe`) — bulk blit of
    /// `count` unmanaged `T` elements. Node type is `void`.
    ArrayElemsCopy {
        elem_ty: TypeId,
        dst: Box<HExpr>,
        dst_off: Box<HExpr>,
        src: Box<HExpr>,
        src_off: Box<HExpr>,
        count: Box<HExpr>,
    },
    /// `Buffer.elems_fill<T>(dst, dst_off, count)` (`@unsafe`) — zero `count` unmanaged elements.
    ArrayElemsFill {
        elem_ty: TypeId,
        dst: Box<HExpr>,
        dst_off: Box<HExpr>,
        count: Box<HExpr>,
    },
    /// A checked permutation; both slots retain their existing ownership tokens.
    ArraySlotSwap {
        elem_ty: TypeId,
        array: Box<HExpr>,
        left: Box<HExpr>,
        other_array: Box<HExpr>,
        right: Box<HExpr>,
    },
    /// `Buffer.free<T>(arr)` (`@unsafe`) — immediately returns `array`'s backing block to the
    /// allocator via `$free`, bypassing reference counting. Any other live reference to the same
    /// block is left dangling; safe only when the caller holds the sole reference. Node type is
    /// `void`.
    ForceFree(Box<HExpr>),
    /// `Buffer.get_unchecked<T>(arr, i)` (`@unsafe`) — `arr[i]` without the bounds check. The
    /// caller proves `0 <= i < arr.length` (e.g. `List<T>`'s `count <= items.length` invariant).
    ArrayGetUnchecked {
        array: Box<HExpr>,
        index: Box<HExpr>,
    },
    /// `Buffer.set_unchecked<T>(arr, i, v)` (`@unsafe`) — `arr[i] = v` without the bounds check,
    /// with ordinary element-store ARC semantics. Node type is `void`.
    ArraySetUnchecked {
        array: Box<HExpr>,
        index: Box<HExpr>,
        value: Box<HExpr>,
    },
    /// An explicit or implicit numeric/object coercion to `ty`.
    Cast(Box<HExpr>),
    /// A source-level downcast from `object` or an interface to the concrete type `ty`: panics
    /// with an invalid-cast error unless the value's runtime tag is `ty`'s, then acts as `Cast`.
    Downcast(Box<HExpr>),
    /// `cond ? then : else_`.
    Ternary {
        cond: Box<HExpr>,
        then_expr: Box<HExpr>,
        else_expr: Box<HExpr>,
    },
    /// `e.await` used as a value (carries the awaited
    /// future's inner type as `ty`).
    Await(Box<HExpr>),
    /// An enum member reference resolved to its integer value.
    EnumValue(i64),
    /// Reads a union value's discriminant (the `i32` variant tag). Emitted when a guarded/nested
    /// pattern `switch` is lowered to an if-chain instead of a `Switch`.
    Discriminant(Box<HExpr>),
    /// Reads payload field `field` of `variant` from union value `base` (whose interned union type is
    /// `union_ty`). Only valid once the discriminant is known to select `variant`.
    UnionField {
        base: Box<HExpr>,
        union_ty: TypeId,
        variant: usize,
        field: usize,
    },
    /// A type test that initializes its optional binding only when it succeeds.
    IsType {
        value: Box<HExpr>,
        target: TypeId,
        binding: Option<LocalId>,
        static_result: Option<bool>,
    },
    /// `typeof(value)` on an `object`/interface/class operand (typed `string`): reads the display
    /// name of `value`'s runtime heap tag. Statically concrete operands are folded to a
    /// `StringLit` in the analyzer instead.
    TypeName {
        value: Box<HExpr>,
    },
    /// The `print`/`println` builtins (`System.print`/`System.println`), lowered to the host
    /// `print_*` imports. Void-typed; only valid in statement position. `newline` appends a `\n`.
    Print {
        arg: Box<HExpr>,
        newline: bool,
    },
    /// A dynamic `js` call whose variadic arguments are marshaled through the shadow stack in a
    /// single host crossing (no per-argument boxing, no heap array). `callee` is the bridge import
    /// (`js.call` / `js.invoke` / fused `js.get_call` / typed `*_as_*` / slot set bridges);
    /// `target` is the JS receiver/callee handle; `via` is an optional property name for fused
    /// `target[via][method](...)` (`get_call`); `method` is the method/property-name string for
    /// `target[name](...)` / `set_slot` (or `None` to call `target(...)` / `index_set_slot`);
    /// `args` are the raw arguments (each with its type, which selects the tagged-slot layout).
    /// Result type is `callee.ret` (usually `js`, or a primitive/`string` for fused unbox bridges,
    /// or `void` for slot sets).
    JsCall {
        callee: Callee,
        target: Box<HExpr>,
        via: Option<Box<HExpr>>,
        method: Option<Box<HExpr>>,
        args: Vec<HExpr>,
    },
}

impl HExpr {
    pub fn new(ty: TypeId, kind: HExprKind) -> Self {
        HExpr { ty, kind }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{HFunction, HParam, Hir, InterfaceTable, LayoutTable};
    use dream_types::{DefKind, TypeCtx};

    #[test]
    fn can_build_a_small_typed_hir() {
        let mut ctx = TypeCtx::new();
        let def = ctx.register(DefKind::Function, "add", vec![]);
        let int = ctx.interner.int();

        // fun add(a: int, b: int): int { return a + b; }
        let body = vec![HStmt::Return(Some(HExpr::new(
            int,
            HExprKind::Binary {
                op: BinOp::Add,
                lhs: Box::new(HExpr::new(int, HExprKind::Var(Binding::Local(LocalId(0))))),
                rhs: Box::new(HExpr::new(int, HExprKind::Var(Binding::Local(LocalId(1))))),
                overflow: Overflow::Checked,
            },
        )))];

        let func = HFunction {
            borrowed_result: false,
            def,
            name: "add".to_string(),
            symbol: "add".to_string(),
            instance: vec![],
            params: vec![
                HParam {
                    local: LocalId(0),
                    name: "a".into(),
                    ty: int,
                    mode: crate::ParamMode::Borrow,
                },
                HParam {
                    local: LocalId(1),
                    name: "b".into(),
                    ty: int,
                    mode: crate::ParamMode::Borrow,
                },
            ],
            ret: int,
            locals: vec![],
            body,
            is_async: false,
            file: None,
            inline: crate::InlineHint::Default,
        };

        let hir = Hir {
            exports: vec![],
            functions: vec![func],
            globals: vec![],
            instances: vec![],
            layouts: LayoutTable::default(),
            imports: vec![],
            c_pointer: None,
            platform_main: None,
            intrinsics: vec![],
            interfaces: InterfaceTable::default(),
            enums: indexmap::IndexMap::new(),
            type_names: indexmap::IndexMap::new(),
            type_symbols: indexmap::IndexMap::new(),
            object_methods: indexmap::IndexMap::new(),
        };
        assert_eq!(hir.functions.len(), 1);
        assert_eq!(hir.functions[0].params.len(), 2);
        assert!(matches!(hir.functions[0].body[0], HStmt::Return(Some(_))));
    }
}
