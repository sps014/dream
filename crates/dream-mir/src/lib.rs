//! The Mid-level IR (MIR): a control-flow graph of basic blocks with explicit, low-level
//! operations.
//!
//! Where HIR keeps structured control flow, MIR desugars everything (if/while/for/foreach/switch/
//! match/ternary/`&&`/`||`/async) into blocks joined by [`Terminator`]s. Reference-counting
//! (`Retain`/`Release`) and allocation are explicit [`Statement`]s, which lets the optimization
//! passes reason about them with ordinary dataflow. The LLVM backend emits this CFG directly;
//! async polls keep a program-counter dispatch.
#![deny(clippy::disallowed_types)]

pub mod abi;
pub(crate) mod analysis;
pub mod async_emit;
pub mod backend;
pub mod build;
pub mod int_ty;
pub mod lower;
pub mod ownership_cache;
pub mod passes;
pub mod pretty;
mod prune;
mod rc_store;
pub mod runtime;
mod simd;
mod union_find;
pub mod verify;
mod visit;

pub use simd::SimdLane;

pub use dream_abi::js_abi;
pub use dream_hir::{BinOp, UnOp};
use dream_types::{DefId, TypeId};
pub use prune::prune_module;
pub(crate) use prune::{HirEdges, hir_body_edges, module_uses_js_bridges};

/// Raises a codegen-time compiler-internal-error: the condition it guards can only be reached if an
/// earlier pass (analysis/lowering) produced MIR that is inconsistent with itself (e.g. a type with
/// no registered layout, a callee missing from the function table). These are compiler bugs, never
/// malformed *user* programs, so there is no source position to attach - but they should still fail
/// with a clear, greppable message rather than a bare `unreachable!`/`expect` panic. The top-level
/// [`crate::driver::compiler::Compiler::compile`] catches the resulting panic and reports it as a
/// [`crate::driver::error::CompileError::Internal`] instead of letting a raw Rust backtrace reach the
/// user.
#[macro_export]
macro_rules! internal_error {
    ($($arg:tt)*) => {
        panic!("internal compiler error: {}\nthis is a compiler bug, not a problem with your program; please file an issue", format!($($arg)*))
    };
}

/// A basic block within a function body.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub struct BlockId(pub u32);

/// An SSA-style local. Locals are the only values; every intermediate result is materialized into a
/// local, so operands are either locals or constants.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub struct Local(pub u32);

/// A module-level global slot (mirrors `hir::GlobalId`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Global(pub u32);

impl serde::Serialize for Global {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        dream_types::portable::serialize_id(
            dream_types::portable::IdSpace::Global,
            self.0 as u64,
            serializer,
        )
    }
}

impl<'de> serde::Deserialize<'de> for Global {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw =
            dream_types::portable::deserialize_id(dream_types::portable::IdSpace::Global, deserializer)?;
        u32::try_from(raw)
            .map(Global)
            .map_err(serde::de::Error::custom)
    }
}

/// A whole program in MIR form.
#[derive(Debug, Default)]
pub struct Mir {
    pub profile: dream_abi::profile::CompileProfile,
    /// Prefer shared function bodies over duplicated MIR in size-oriented builds.
    pub optimize_for_size: bool,
    /// Emit source/function metadata from ordinary source markers, without preserving locals
    /// or disabling production frame packing and optimization.
    pub perf_symbols: bool,
    /// The module links into the main executable, never into a shared object, so
    /// internalized thread-locals may use the executable-only TLS models.
    pub executable: bool,
    pub exports: Vec<(DefId, String)>,
    pub functions: Vec<MirFunction>,
    /// Pre-lowered async poll bodies corresponding to the async functions in `functions`
    /// (in the exact same order). Separated so `functions.len()` maps 1:1 to user functions.
    pub polls: Vec<MirFunction>,
    /// Module-level variable slots, so the backend can declare a global per slot.
    pub globals: Vec<MirGlobal>,
    /// Field/offset layout of every nominal type, carried from HIR for the backend to lower
    /// field/index access.
    pub layouts: dream_hir::LayoutTable,
    /// Host/extern imports, carried verbatim from HIR for the backend to emit `(import ...)`.
    pub imports: Vec<dream_hir::HImport>,
    /// The core C pointer value has pointer ABI inside C records.
    pub c_pointer: Option<TypeId>,
    /// See [`dream_hir::Hir::platform_main`].
    pub platform_main: Option<String>,
    /// `@intrinsic` externs: `(callee DefId, intrinsic key)`. Carried from HIR so the backend's
    /// symbol table resolves intrinsic call targets (to the runtime helper `$<key>`, or the async
    /// scheduler for `sleep`) instead of the `$def{N}` fallback.
    pub intrinsics: Vec<(DefId, String)>,
    /// True when any function contains `defer` (so last-ref helpers may enqueue).
    pub uses_defer: bool,
    /// True when any function reads a runtime type name (`typeof` on an `object`/interface/class),
    /// so the backend emits the `dream_object_type_name` tag router. Tracked separately from the
    /// protocol routers, which additionally force every tagged type's `to_string`/`hash_code`.
    pub uses_type_name: bool,
    /// Interface dispatch metadata: ordered interfaces (index = `iface_id`) + per-class concrete
    /// method definitions. Drives the itable data + dispatch trampolines emitted by the backend.
    pub interfaces: dream_hir::InterfaceTable,
    /// C-style enum members for debug decode (see [`dream_hir::Hir::enums`]).
    pub enums: dream_hir::EnumDebugTable,
    /// Display name of every tagged nominal type (see [`dream_hir::Hir::type_names`]), which the
    /// `typeof` tag router returns.
    pub type_names: dream_hir::TypeNameTable,
    pub type_symbols: dream_hir::TypeNameTable,
    pub object_methods: indexmap::IndexMap<TypeId, dream_hir::ObjectMethods>,
    /// `(function def, instance, local)` whose `New` is built in the function's C frame (see
    /// `passes::frame_alloc`), mapped to the largest field payload, in bytes after the heap
    /// header, of any class constructed into it. The local's declared type cannot size the
    /// buffer: it may be a header-only supertype such as `object`.
    pub frame_objects: std::collections::BTreeMap<(DefId, Vec<TypeId>, Local), u32>,
    /// Set once the ownership preparation pipeline has inserted explicit retains and releases.
    pub ownership_prepared: bool,
}

/// A module-level variable slot (declared as one mutable backend global).
#[derive(Debug)]
pub struct MirGlobal {
    pub id: Global,
    /// The program-unique source name, which identifies the slot across compilations.
    pub name: String,
    pub ty: TypeId,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct MirFunction {
    /// Returns a +0 alias anchored by the first borrowed parameter.
    pub borrowed_result: bool,
    /// The nominal def this function (or generic instance) belongs to. The emitted symbol is derived
    /// from `(def, instance)` so call sites and headers agree and generic instances stay distinct.
    pub def: DefId,
    pub symbol: String,
    /// Concrete type args when this is a monomorphized instance body; empty otherwise.
    pub instance: Vec<TypeId>,
    pub name: String,
    pub params: Vec<Local>,
    pub ret: TypeId,
    /// Typed declaration for every local (params included), indexed by `Local.0`.
    pub locals: Vec<LocalDecl>,
    pub blocks: Vec<BasicBlock>,
    pub entry: BlockId,
    pub is_async: bool,
    /// Release-only proof that the entire fresh-graph builder can share a construction gate.
    /// When `is_async`, the full typed HIR function preserved for the coroutine transform.
    pub hir_fn: Option<dream_hir::HFunction>,
    /// Source-file path this function was declared in; `None` for synthesized functions. Names the
    /// file in debug info and in panic locations.
    pub file: Option<String>,
    pub inline: dream_hir::InlineHint,
}

impl MirFunction {
    pub fn block(&self, id: BlockId) -> &BasicBlock {
        &self.blocks[id.0 as usize]
    }

    pub fn block_mut(&mut self, id: BlockId) -> &mut BasicBlock {
        &mut self.blocks[id.0 as usize]
    }

    pub fn local_ty(&self, local: Local) -> TypeId {
        self.locals[local.0 as usize].ty
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct LocalDecl {
    pub ty: TypeId,
    /// Optional source name (params/user `let`s); synthetic temporaries have `None`.
    pub name: Option<String>,
    /// True for a `ref` parameter whose value-struct-typed slot (see
    /// `src/mir/emit/valuetype.rs::ValueFrame`) must alias the caller's storage in place rather than
    /// take a private copy — the same treatment the `this` receiver already gets. Also set by the
    /// inliner when remapping a callee `this`/`ref` into the caller so [`ValueFrame`] keeps it as a
    /// borrow. Meaningless (and always `false`) for a local whose type is not a value struct.
    pub is_ref: bool,
    /// True for a sink/owned parameter: the callee owns the incoming +1 (released at scope exit
    /// unless transferred into a container without a second retain). Always `false` for non-params.
    /// After sink-default ABI, unmarked RC params set this; `borrow` / `ref` / `this` clear it.
    pub is_take: bool,
    /// Non-owning RC alias (typically a field/index load). Excluded from RcInsertion ownership
    /// retains and scope-exit releases. Always `false` for params.
    pub is_cursor: bool,
    /// Owning value local whose destructor runs via explicit [`Statement::ValueDrop`] (inliner
    /// splices these at the inlined continuation) rather than function-frame teardown. Still gets a
    /// shadow-stack slot; excluded from [`ValueFrame`] teardown so it is not double-dropped.
    pub manual_drop: bool,
    /// Value-struct local whose reference fields only hold frame-stable values (see
    /// `passes::value_borrow`): its reference field stores skip RC and it has no drop glue.
    pub borrows_refs: bool,
}

#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize)]
pub struct BasicBlock {
    pub stmts: Vec<Statement>,
    pub terminator: Terminator,
}

/// A straight-line operation with no control-flow effect.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub enum Statement {
    RawStore {
        address: Operand,
        value: Operand,
        ty: TypeId,
    },
    /// `place = rvalue`.
    Assign(Place, Rvalue),
    /// Increment the refcount of a reference operand.
    Retain(Operand),
    /// Decrement the refcount of a reference operand (and free at zero).
    Release(Operand),
    /// Prints `Operand` (a `string`-typed panic message, always a compile-time-known literal built
    /// during HIR emission) via the shared `dream_panic_at` runtime helper with the statement's
    /// source location, then aborts.
    /// The single, shared halt point for every runtime failure: array/string bounds checks,
    /// division by zero, bad object-unbox casts, null-reference dereference, and the user-callable
    /// `panic(msg)` builtin. Like [`Statement::Print`], it is an observable side effect: passes must
    /// not delete, hoist, or reorder it, and code that follows it in the same block is unreachable at
    /// runtime (though still validated, since the `abort` inside `dream_panic_at` — not this
    /// statement itself — is what actually diverges).
    Panic(Operand),
    /// A call evaluated for its effect only (return value discarded).
    Call { callee: Callee, args: Vec<Operand> },
    /// A dynamic `js` call (shadow-stack slots) evaluated for effect only — used for void bridges
    /// such as `set_slot` / `index_set_slot`. Same calling convention as [`Rvalue::JsCall`]; the
    /// emitter drops a non-void result when present. Exists as a statement so a void-returning
    /// `JsCall` at expression-statement position does not materialize into a temp `local.set`
    /// with nothing on the stack (see [`Statement::Call`]/ [`Statement::IndirectCall`]).
    JsCall {
        callee: Callee,
        target: Operand,
        via: Option<Operand>,
        method: Option<Operand>,
        args: Vec<(Operand, TypeId)>,
    },
    /// An interface method call evaluated for effect only (result dropped if any). See
    /// [`Rvalue::InterfaceCall`].
    InterfaceCall {
        receiver: Operand,
        #[serde(with = "dream_hir::interface_index")]
        iface_id: usize,
        method_slot: usize,
        sig: TypeId,
        args: Vec<Operand>,
    },
    /// An indirect call through a function-pointer operand, evaluated for effect only (result
    /// dropped if any — see [`Rvalue::IndirectCall`]). Exists as its own statement (rather than
    /// always materializing `Rvalue::IndirectCall` into a temp) for the same reason
    /// [`Statement::Call`] does: a `void`-returning boxed `fun(...)` value called at statement
    /// position (e.g. a capturing closure passed to `Task.spawn`/a method-group value) has no
    /// result to assign, and materializing one anyway would emit a `local.set`/`drop` with nothing
    /// on the stack.
    IndirectCall {
        target: Operand,
        /// Interned `fun(...): ret` shape for the `call_indirect` type immediate (see
        /// [`Rvalue::IndirectCall`]).
        sig: TypeId,
        args: Vec<Operand>,
    },
    /// The `print`/`println` builtins: the argument's `to_string` for its interned type `ty`, written
    /// through the host `print_string` import; `newline` appends `\n`.
    Print {
        arg: Operand,
        ty: TypeId,
        newline: bool,
    },
    /// No-op; left behind by passes that delete statements without renumbering.
    Nop,
    /// A debug-info source-line marker (1-based line within the function's source file). Emitted only
    /// under debug-info; the backend lowers it to a `dream_debug.line` host-hook call and it is a
    /// side-effecting barrier that optimization passes preserve (they must not reorder observable
    /// operations across it or delete it). Carries no value and reads no locals.
    DebugLine(u32),
    /// A compile-time-only source-line marker (1-based line within the function's source file),
    /// always present (unlike [`Statement::DebugLine`], which requires `-g`). Emits no code: the
    /// backend records it as the current line, which every following panic (automatic checks and
    /// `System.panic`) reports as `file:line`. Passes keep it in order like [`Statement::DebugLine`];
    /// the inliner drops a callee's markers so inlined code reports the call site's line.
    SourceLine(u32),
    /// `Buffer.elems_copy<T>(dst, dst_off, src, src_off, count)` (`@unsafe`) — bulk
    /// `memory.copy` of `count` unmanaged elements. Void-typed, so a statement (not an `Rvalue`).
    ArrayElemsCopy {
        elem_ty: TypeId,
        dst: Operand,
        dst_off: Operand,
        src: Operand,
        src_off: Operand,
        count: Operand,
    },
    /// `Buffer.elems_fill<T>(dst, dst_off, count)` (`@unsafe`) — zero `count` unmanaged elements
    /// via `memory.fill`. Void-typed, so a statement (not an `Rvalue`).
    ArrayElemsFill {
        elem_ty: TypeId,
        dst: Operand,
        dst_off: Operand,
        count: Operand,
    },
    /// A checked permutation; both slots retain their existing ownership tokens.
    ArraySlotSwap {
        elem_ty: TypeId,
        array: Operand,
        left: Operand,
        other_array: Operand,
        right: Operand,
    },
    /// `Buffer.free<T>(arr)` (`@unsafe`) — unconditionally `$free`s `array`'s backing block via the
    /// allocator, bypassing reference counting. Modeled as a statement (not an `Rvalue`) since it
    /// has no result — `Buffer.free` is typed `void`.
    ForceFree(Operand),
    /// Acquires the reentrant lock word at address `Operand` (an `i32`, `obj_ptr + layout.size` for
    /// the `lock` statement's `@shared class` target — see `src/mir/abi.rs`'s `@shared class`
    /// header-extension note). Emitted by `lower_lock`; released by a matching
    /// [`Statement::LockRelease`] on every exit path out of the guarded body.
    LockAcquire(Operand),
    /// Releases one level of the reentrant lock word acquired by a matching
    /// [`Statement::LockAcquire`].
    LockRelease(Operand),
    /// Enters a `defer` pool (`depth++`).
    DeferEnter,
    /// Leaves a `defer` pool: drain at most `Operand` (`uint`) last-ref destroys, then `depth--`.
    DeferLeave(Operand),
    /// Begin a unique-graph bump region: subsequent heap `New`s while the region is active come
    /// from a rewindable TLS slab. Inserted only when the matching [`Statement::RegionLeave`]
    /// reclaims a uniquely owned graph with no `del`.
    RegionEnter,
    /// Rewind the current unique-graph region (O(1) free of every block allocated since the
    /// matching [`Statement::RegionEnter`]). Replaces [`Statement::Release`] of the graph
    /// root so destroy does not walk/recycle per node.
    RegionLeave,
    /// `out[i..i+L] = a[i..i+L] ⊕ b[i..i+L]` (or splat RHS) as one WASM `v128` op.
    SimdV128 {
        lane: SimdLane,
        op: crate::BinOp,
        dest: Operand,
        lhs: Operand,
        rhs: Operand,
        index: Operand,
        splat_rhs: Option<Operand>,
        /// When true, `dest`/`lhs`/`rhs` are already element addresses (IV bump pointers).
        ptr_addr: bool,
    },
    /// Runs value-struct / value-union drop glue for an owning local (`$__vs_drop_<T>`), then zeros
    /// its shadow-stack slot. Used by the inliner so spliced callee locals are torn down at the
    /// inlined continuation rather than the caller's function exit (see [`LocalDecl::manual_drop`]).
    /// Side-effecting: passes must not delete it.
    ValueDrop(Local),
    /// `$__vs_retain_<T>` on an owning value local (still-live struct copy or call-arg).
    /// Side-effecting: passes must not delete it.
    ValueRetain(Local),
    /// Zero a moved-from value local's slot without `$__vs_drop_<T>` (nested refs transferred).
    /// Pairs with [`LocalDecl::manual_drop`] so frame teardown does not drop it again.
    /// Side-effecting: passes must not delete it.
    ValueKill(Local),
}

/// How a block transfers control. Every block ends in exactly one terminator.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub enum Terminator {
    Goto(BlockId),
    /// Two-way branch on a boolean operand.
    If {
        cond: Operand,
        then_blk: BlockId,
        else_blk: BlockId,
    },
    /// Multi-way branch (lowers to `br_table`): integer `value` matched against `targets`, falling
    /// through to `default`.
    Switch {
        value: Operand,
        targets: Vec<(i64, BlockId)>,
        default: BlockId,
    },
    Return(Option<Operand>),
    /// Completes the enclosing async task (`$dream_complete`) in a poll function. Used only by the
    /// async coroutine transform; synchronous functions use [`Terminator::Return`].
    AsyncComplete(Option<Operand>),
    /// A coroutine suspend point (`await`): the block ends by parking the task on `future`; when the
    /// future settles the poll resumes at `resume`, where the awaited result is bound to `dest` (if
    /// the value is used). Emitted only by the async coroutine transform. `resume`'s block id doubles
    /// as the saved poll state (`Future.state`).
    Await {
        future: Operand,
        dest: Option<Local>,
        resume: BlockId,
    },
    /// A tail call in return position (`return f(args);`), emitted as WASM `return_call $f`.
    /// Introduced by the `tco` pass only for all-scalar signatures (no value-struct/sret ABI), so
    /// the current frame's teardown never invalidates an argument. Has no successor blocks — control
    /// leaves the function.
    TailCall {
        callee: Callee,
        args: Vec<Operand>,
    },
    /// Statically unreachable (e.g. after a diverging call); the placeholder default.
    #[default]
    Unreachable,
}

impl Terminator {
    /// The successor blocks of this terminator, for CFG traversal.
    pub fn successors(&self) -> Vec<BlockId> {
        match self {
            Terminator::Goto(b) => vec![*b],
            Terminator::If {
                then_blk, else_blk, ..
            } => vec![*then_blk, *else_blk],
            Terminator::Switch {
                targets, default, ..
            } => {
                let mut s: Vec<BlockId> = targets.iter().map(|(_, b)| *b).collect();
                s.push(*default);
                s
            }
            Terminator::Await { resume, .. } => vec![*resume],
            Terminator::Return(_)
            | Terminator::AsyncComplete(_)
            | Terminator::TailCall { .. }
            | Terminator::Unreachable => vec![],
        }
    }
}

/// An assignable location.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub enum Place {
    Local(Local),
    Global(Global),
    /// `base.field` — `field` is the resolved field index.
    Field {
        base: Local,
        field: usize,
    },
    /// `base[index]`. `unchecked` is set by ABC / foreach lowering when `index` is already proven
    /// in range, so emit skips the `dream_array_at` bounds check.
    Index {
        base: Local,
        index: Box<Operand>,
        unchecked: bool,
    },
    /// `ptr` already holds the byte address of an array element (IV strength reduction).
    Deref {
        ptr: Local,
        elem_ty: TypeId,
    },
}

impl Place {
    pub fn index(base: Local, index: Operand) -> Self {
        Place::Index {
            base,
            index: Box::new(index),
            unchecked: false,
        }
    }

    pub fn index_unchecked(base: Local, index: Operand) -> Self {
        Place::Index {
            base,
            index: Box::new(index),
            unchecked: true,
        }
    }
}

/// A readable value: a local/global read or a constant. (All complex computation is an [`Rvalue`].)
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub enum Operand {
    Copy(Place),
    Const(Const),
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum Const {
    /// A 32-bit integer literal (`int`/`uint`/`byte` — anything that lowers to `i32`).
    Int(i64),
    /// A 64-bit integer literal (`long`/`ulong`), kept distinct from [`Const::Int`] so the backend
    /// emits `i64.const` rather than truncating to `i32.const`.
    Long(i64),
    /// A 64-bit float literal (`double`), emitted as `f64.const`.
    Float(f64),
    /// A 32-bit float literal (`float`), kept distinct from [`Const::Float`] so the backend emits
    /// `f32.const` rather than widening to `f64.const`.
    F32(f32),
    /// A `float16` literal, held as its IEEE binary16 bits (Rust has no stable `f16`).
    F16(u16),
    Bool(bool),
    Char(char),
    /// An interned string; the backend resolves the pointer.
    Str(String),
    /// The null pointer.
    Null,
}

impl Const {
    /// Optimizer facts must distinguish signed zero and compare NaN payloads reflexively.
    pub(crate) fn identical(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Float(x), Self::Float(y)) => x.to_bits() == y.to_bits(),
            (Self::F32(x), Self::F32(y)) => x.to_bits() == y.to_bits(),
            _ => self == other,
        }
    }
}

/// The right-hand side of an assignment: any computation producing a single value.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub enum Rvalue {
    RawLoad {
        address: Operand,
        ty: TypeId,
    },
    /// Constructor-free zero initialization of storage at this concrete type.
    Zero(TypeId),
    /// Acquire an owned snapshot of a weak/unowned field under the observer lock.
    ObservedLoad(Operand),

    Use(Operand),
    /// Transfers `src`'s existing `+1` to the destination without retaining. The producer
    /// explicitly nulls the source afterwards so later cleanup cannot release the transferred token.
    /// RC insertion records container moves; inlining preserves owning call returns this way.
    ///
    /// `src` is a [`Local`] rather than an [`Operand`] so copy propagation cannot substitute a
    /// borrowed alias and separate the ownership transfer from the source's null assignment.
    Move {
        src: Local,
        /// The widening the equivalent [`Rvalue::Cast`] would have applied, if any.
        cast: Option<(TypeId, TypeId)>,
    },
    /// Branchless selection `cond ? then_val : else_val`, lowered to WASM `select`. Both value
    /// operands are evaluated eagerly, so if-conversion only produces this for side-effect- and
    /// trap-free scalar operands (constants / plain local reads).
    Select {
        cond: Operand,
        then_val: Operand,
        else_val: Operand,
    },
    /// Integer or float arithmetic, comparison, or bitwise op. Integer arithmetic wraps at the
    /// operation's width (see [`int_ty`]); integer division by zero panics.
    Binary(BinOp, Operand, Operand),
    Unary(UnOp, Operand),
    /// Integer `+ - * / % << >>` that panics on overflow (a result outside the type, or a shift
    /// count outside `0..bits`). Only emitted for ops that can overflow for the type.
    CheckedBinary(BinOp, Operand, Operand),
    /// Integer negation that panics on overflow.
    CheckedNeg(Operand),
    /// `string.len()` via a runtime `$str_scalar_len` call (UTF-16 code-unit count).
    StrLen(Operand),
    /// `string.byte_size()` via a runtime `$str_byte_size` call (`unit_len * 2`).
    StrByteSize(Operand),
    /// `string.char_at(i)`: string, code-unit index, and whether ABC proved the index in range
    /// (skip the emit-site `ge_u` check). The load is always inlined as `i32.load16_u`.
    CharAt(Operand, Operand, bool),
    /// `string.byte_at(i)`: string, payload-byte index, and ABC `unchecked` (same as [`Self::CharAt`]).
    ByteAt(Operand, Operand, bool),
    /// Address of the string's UTF-16 payload bytes (slice parent or inline units). The bits are a
    /// host pointer stored in an `int` local, widened to pointer size on native.
    StrBytes(Operand),
    /// Byte load `ptr[index]`. `ptr` is a [`Self::StrBytes`] result. A `Some` bound is the
    /// string's [`Self::StrLen`]; the load panics unless `index < 2 * bound`.
    LoadU8(Operand, Operand, Option<Operand>),
    /// UTF-16 code-unit load `ptr[index]`. `ptr` is a [`Self::StrBytes`] result. A `Some` bound
    /// is the string's [`Self::StrLen`]; the load panics unless `index < bound`.
    LoadU16(Operand, Operand, Option<Operand>),
    /// `Buffer.alloc<T>(len)` — allocate a zero-initialized `T[]` block of a runtime length.
    /// `closure_env` allocates a `TAG_CLOSURE_ENV` block (see `HExprKind::ArrayNew`); it rides on the
    /// rvalue so passes that move the allocation into a temp cannot drop the tag.
    ArrayNew {
        elem_ty: TypeId,
        len: Operand,
        closure_env: bool,
    },
    /// The object-protocol `x.hash_code()` — dispatch on the operand's static type to a hash helper.
    HashCode(Operand),
    /// The object-protocol `x.to_string()` — dispatch on the operand's static type to a formatter.
    ToString(Operand),
    /// String concatenation of two or more operands. Length 2 → `$concat_strings`; length 3 →
    /// `$concat_strings3` (flattened from nested `a + b + c` so no intermediate temp).
    Concat(Vec<Operand>),
    /// `"…" + int.to_string() + "…"` fused into one alloc (`$concat_str_int_str`). `suffix` may be
    /// the empty string for the two-piece `"…" + int` shape.
    ConcatInt {
        prefix: Operand,
        value: Operand,
        suffix: Operand,
    },
    /// A C-style enum's `to_string()` — the operand's discriminant mapped to its interned
    /// variant-name string. `arms` is `(discriminant, variant name)`; an unmatched value produces
    /// the empty string.
    EnumName {
        value: Operand,
        arms: Vec<(i64, String)>,
    },
    /// A direct call returning a value.
    Call {
        callee: Callee,
        args: Vec<Operand>,
    },
    /// An indirect call through a raw function-table index (`target` is `int`). `sig` is the
    /// interned `fun(...): ret` shape selecting the `call_indirect` type immediate — not carried on
    /// `target`'s type, so ARC never treats a table index as a reference `fun`/funcbox.
    IndirectCall {
        target: Operand,
        sig: TypeId,
        args: Vec<Operand>,
    },
    /// A dynamically-dispatched interface method call. Lowered to a call to the generated dispatch
    /// trampoline for `(iface_id, method_slot)`, which reads the receiver's tag, indexes the
    /// interface's itable, and `call_indirect`s the concrete method. `receiver` is `this` (arg 0),
    /// `sig` the `fun(this, params): ret` signature type, and `ret` the result type at this site.
    InterfaceCall {
        receiver: Operand,
        #[serde(with = "dream_hir::interface_index")]
        iface_id: usize,
        method_slot: usize,
        sig: TypeId,
        args: Vec<Operand>,
        ret: TypeId,
    },
    /// A first-class reference to a (possibly monomorphized) function, materialized as its index in
    /// the module's function table. Used when a function name is taken as a value (`let f = foo;`).
    FuncRef(Callee),
    /// Allocate and construct a struct instance. `ty` is the constructed value's interned type (the
    /// layout key, distinguishing generic instances); `def` tags the allocation. When `ctor` is
    /// `Some`, `args` are the user constructor's arguments (the backend allocates, zeroes, then calls
    /// `ctor(this, args)`); when `None`, the implicit zero-arg default constructor takes no args and
    /// every field is zero-initialized.
    New {
        def: DefId,
        ty: TypeId,
        ctor: Option<NewCtor>,
        args: Vec<Operand>,
    },
    /// Inline positional tuple construction: zero the destination then store each element at its
    /// layout field offset. Always a value type (never heap-allocated).
    Tuple {
        ty: TypeId,
        elems: Vec<Operand>,
    },
    /// Construct a union variant. `ty` is the union's interned type (the layout key).
    UnionNew {
        def: DefId,
        ty: TypeId,
        variant: usize,
        args: Vec<Operand>,
    },
    /// Allocate an array literal of `elem_ty` from the given element operands.
    ArrayLit {
        elem_ty: TypeId,
        elems: Vec<Operand>,
    },
    /// The stored length of an array.
    ArrayLen(Operand),
    /// `Bytes.of<T>(v)` — allocate a `byte[]` of `T`'s inline byte size and raw-copy the value's
    /// bytes into its payload. `value` pushes the value's (inline) address; `ty` is `T`.
    /// With `wire`, the destination is instead a `string` holding one code unit per byte.
    ToBytes {
        value: Operand,
        ty: TypeId,
        wire: bool,
    },
    /// `Bytes.to<T>(bytes)` — allocate a fresh block of `T`'s inline byte size (tagged as `T`) and
    /// raw-copy the `byte[]` buffer's payload into it. `bytes` pushes the buffer; `ty` is `T`.
    /// With `wire`, `bytes` is a one-code-unit-per-byte `string` and `T` is a scalar or value
    /// struct decoded in place, so nothing is allocated.
    FromBytes {
        bytes: Operand,
        ty: TypeId,
        wire: bool,
    },
    /// `Buffer.realloc<T>(arr, new_len)` (`@unsafe`) — resizes `array`'s backing block via the
    /// allocator's `$realloc`, preserving the overlapping prefix and zero-filling any grown tail.
    ArrayRealloc {
        elem_ty: TypeId,
        array: Operand,
        new_len: Operand,
    },
    /// Transfers a checked array slot's token to the result and zeroes the source.
    ArraySlotTake {
        elem_ty: TypeId,
        array: Operand,
        index: Operand,
    },
    /// A numeric/object coercion. Carries `(value, from_ty, to_ty)`; the source type is captured at
    /// lowering time so later constant propagation (which can replace the value with a bare `Const`
    /// that no longer distinguishes `int`/`uint`/`byte`) cannot lose the signedness needed to pick the
    /// correct widening/narrowing instruction.
    Cast(Operand, TypeId, TypeId),
    /// The active-variant discriminant of a union value (the `i32` at offset 0). Used to drive a
    /// `match` on union variants. Carries the union's interned type so niche-encoded unions
    /// (represented as the payload pointer itself) derive the discriminant from nullness even when
    /// copy propagation has replaced the operand with something of a different type.
    Discriminant {
        base: Operand,
        ty: TypeId,
    },
    /// Reads one payload field of a union variant: `base` is the union pointer, `ty` its interned
    /// union type (the layout key), `variant` the discriminant, and `field` the payload field index.
    /// The backend resolves the byte offset + load width from the union layout. Only sound in an arm
    /// already known (by discriminant dispatch) to hold this variant.
    UnionField {
        base: Operand,
        ty: TypeId,
        variant: usize,
        field: usize,
    },
    /// A runtime type test `value is T`: compares the boxed value's `$object_tag` against the tag of
    /// `TypeId`. Yields `bool`.
    IsType(Operand, TypeId),
    /// `typeof(value)` on a value whose static type cannot pin the concrete one: maps the runtime
    /// `$object_tag` to that type's display name. Yields a (static, immortal) `string`.
    TypeName(Operand),
    /// A dynamic `js` call marshaled through the shadow stack: the emitter reserves `argc * 16` bytes
    /// below `$__sp`, writes one tagged 16-byte slot per argument (tag + aux + 8-byte payload),
    /// invokes `callee` with `(target, [viaPtr,] [namePtr,] argsPtr, argc)`, then restores `$__sp`.
    /// `via` is `Some(propPtr)` for fused `target[prop][method](...)`; `method` is `Some(namePtr)`
    /// for `target[name](...)` / property slot-set and `None` for calling `target(...)` / index
    /// slot-set; each argument carries its `TypeId` so emit can pick the slot tag. One boundary
    /// crossing, no per-arg boxing, no heap allocation.
    JsCall {
        callee: Callee,
        target: Operand,
        via: Option<Operand>,
        method: Option<Operand>,
        args: Vec<(Operand, TypeId)>,
    },
}

/// The user constructor and its ownership argument contract.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct NewCtor {
    pub def: DefId,
    pub take_params: Vec<bool>,
    /// Release proved that this constructor only initializes fresh fields from its arguments.
    pub field_init: bool,
}

/// A resolved call target carried into MIR. The backend derives the emitted symbol from
/// `(def, args)`; `ret` is the concrete return type at this site.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Callee {
    /// Direct-call result is +0 and must be retained by an owning destination.
    pub borrowed_result: bool,
    pub def: DefId,
    pub args: Vec<TypeId>,
    pub ret: TypeId,
    /// Per-argument `take` flags from the callee declaration (empty = none).
    pub take_params: Vec<bool>,
}

#[cfg(test)]
mod tests {
    use crate::lower::lower_function;
    use crate::passes::PassManager;
    use dream_hir::{Binding, HExpr, HExprKind, HFunction, HParam, HStmt, LocalId};
    use dream_types::{DefKind, TypeCtx};

    /// Exercises the middle end: build typed HIR, lower to a MIR CFG and run the optimization
    /// pipeline. Emission is covered by the root crate's LLVM tests, which need the toolchain.
    #[test]
    fn hir_to_optimized_mir() {
        let mut ctx = TypeCtx::new();
        let def = ctx.register(DefKind::Function, "add", vec![]);
        let int = ctx.interner.int();

        // fun add(a: int, b: int): int { return a + b; }
        let func = HFunction {
            borrowed_result: false,
            def,
            name: "add".into(),
            symbol: "add".into(),
            instance: vec![],
            params: vec![
                HParam {
                    local: LocalId(0),
                    name: "a".into(),
                    ty: int,
                    mode: dream_hir::ParamMode::Borrow,
                },
                HParam {
                    local: LocalId(1),
                    name: "b".into(),
                    ty: int,
                    mode: dream_hir::ParamMode::Borrow,
                },
            ],
            ret: int,
            locals: vec![],
            is_async: false,
            file: None,
            inline: dream_hir::InlineHint::Default,
            body: vec![HStmt::Return(Some(HExpr::new(
                int,
                HExprKind::Binary {
                    op: dream_hir::BinOp::Add,
                    lhs: Box::new(HExpr::new(int, HExprKind::Var(Binding::Local(LocalId(0))))),
                    rhs: Box::new(HExpr::new(int, HExprKind::Var(Binding::Local(LocalId(1))))),
                    overflow: dream_hir::Overflow::Checked,
                },
            )))],
        };

        let (mut mir, mut poll) =
            lower_function(&func, &ctx.interner, &dream_hir::LayoutTable::default());
        PassManager::default_pipeline().run(&mut mir, &ctx.interner);
        if let Some(p) = &mut poll {
            PassManager::async_poll_pipeline().run(p, &ctx.interner);
        }
        let program = crate::Mir {
            functions: vec![mir],
            polls: poll.into_iter().collect(),
            ..Default::default()
        };
        let add = &program.functions[0];
        let checked_add = add.blocks.iter().flat_map(|b| &b.stmts).any(|s| {
            matches!(
                s,
                crate::Statement::Assign(_, crate::Rvalue::CheckedBinary(crate::BinOp::Add, ..))
            )
        });
        assert!(checked_add, "{:?}", add.blocks);
        assert!(
            add.blocks
                .iter()
                .any(|b| matches!(b.terminator, crate::Terminator::Return(Some(_)))),
            "{:?}",
            add.blocks
        );
    }
}

pub(crate) mod ownership;
