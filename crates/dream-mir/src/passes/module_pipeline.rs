//! Module transformations invalidate function caches by ending their scope.

use super::*;
use crate::ownership_cache::OwnershipCache;

/// Whole-module optimization: reference-counting insertion, then aggressive tree-shaking interleaved
/// with function inlining, run to a fixpoint.
///
/// Crucially, `RcInsertion` runs *before* inlining. Dream has deterministic, reference-counted
/// destruction, so a local reference's lifetime must end at the point its owning function returns —
/// not at the caller's scope exit. Inserting RC first bakes each callee's scope-exit `Release`s into
/// its body, so inlining copies them to the return site (the continuation), preserving object
/// lifetimes exactly. Inlining a callee whose value it *returns* moves the transferred `+1` into the
/// call's destination via an explicit `Move`, which is balanced because the callee already skipped
/// releasing the returned value.
///
/// [`ExpandSimpleCtors`] runs *before* [`RcInsertion`] so `o.field = arg` is what RC sees, not a
/// `New` whose args are all treated as sinks. Then
/// [`crate::driver`] runs the per-function [`PassManager`].
pub fn optimize_module(mir: &mut Mir, interner: &TypeInterner) {
    optimize_module_opts(mir, interner, true, &mut MirDump::disabled(), None)
}

/// Like [`optimize_module`], but `inline` can be disabled. Debug-info builds turn inlining off so
/// each user function keeps its own body (and thus its own call-stack frame + local variables),
/// which the interactive debugger relies on. Reference-counting insertion + dead-function pruning
/// still run in both modes since they are correctness-relevant, not just optimizations. Every
/// module stage is reported to `dump` under its pass name. `cache` supplies and receives
/// persisted reference-count insertion results.
pub fn optimize_module_opts(
    mir: &mut Mir,
    interner: &TypeInterner,
    inline: bool,
    dump: &mut MirDump,
    cache: Option<&mut OwnershipCache>,
) {
    optimize_module_rounds(mir, interner, inline, dump, 8, cache);
}

pub(super) fn optimize_module_rounds(
    mir: &mut Mir,
    interner: &TypeInterner,
    inline: bool,
    dump: &mut MirDump,
    max_rounds: usize,
    cache: Option<&mut OwnershipCache>,
) {
    // Debug-info builds keep each async body in its own poll frame for the debugger.
    if inline && module_stage(ready_await::STAGE, || ready_await::run(mir, interner)) {
        dump.module(ready_await::STAGE, mir, interner);
    }
    prepare_ownership(mir, interner, dump, cache);
    // RC must be inserted before any inlining, or callee scope-exit releases won't be baked into
    // the bodies the inliner copies.
    debug_assert!(mir.ownership_prepared, "RcInsertion must run before the inliner");
    if inline {
        let _ = Devirt.run(mir, interner);
        dump.module(Devirt.name(), mir, interner);
        let _ = inline::recursive::run(mir, interner);
        dump.module("recursive-inline", mir, interner);
        let inliner = Inliner;
        for round in 0..max_rounds {
            let mut changed = {
                let _stage = tracing::info_span!("module_pass", pass = "inline", round).entered();
                inliner.run(mir, interner)
            };
            changed |= function_targets::run(mir, interner);
            dump.module(function_targets::STAGE, mir, interner);
            // Drop callees left with no remaining call sites after inlining (plus their transitively
            // dead callees), then loop: the smaller module may expose more inlining.
            crate::prune_module(mir, interner);
            dump.module(inliner.name(), mir, interner);
            if !changed {
                break;
            }
            let _ = Devirt.run(mir, interner);
            dump.module(Devirt.name(), mir, interner);
            if round + 1 == max_rounds {
                limits::reached(limits::Limit::Inline, max_rounds, None);
            }
        }
    }
    let _ = UniqueRegion.run(mir, interner);
    dump.module(UniqueRegion.name(), mir, interner);
    let _ = rc::held::run(mir, interner);
    dump.module(rc::held::STAGE, mir, interner);
    let _ = rc::elide_proven(mir, interner);
    dump.module("rc-proven-elision", mir, interner);
    let _ = SroaManaged.run(mir, interner);
    dump.module(SroaManaged.name(), mir, interner);
    let _ = slice_measure::run(mir, interner);
    dump.module(slice_measure::STAGE, mir, interner);
}

/// Ownership lowering is mandatory even when every optional optimization is disabled.
fn prepare_ownership(
    mir: &mut Mir,
    interner: &TypeInterner,
    dump: &mut MirDump,
    cache: Option<&mut OwnershipCache>,
) {
    module_stage("prune", || crate::prune_module(mir, interner));
    module_stage(ExpandSimpleCtors.name(), || {
        ExpandSimpleCtors.run(mir, interner)
    });
    dump.module(ExpandSimpleCtors.name(), mir, interner);
    // Before RC insertion: address-taken functions move their parameter retains to the callee so a
    // funcbox call site can pass at +0 (see `funcbox_abi`).
    module_stage(FuncboxAbi.name(), || {
        let _ = FuncboxAbi.run(mir, interner);
        crate::prune_module(mir, interner);
    });
    dump.module(FuncboxAbi.name(), mir, interner);
    module_stage(function_targets::STAGE, || {
        function_targets::run(mir, interner)
    });
    dump.module(function_targets::STAGE, mir, interner);
    module_stage(param_modes::STAGE, || param_modes::run(mir, interner));
    dump.module(param_modes::STAGE, mir, interner);
    module_stage(ownership_args::STAGE, || ownership_args::run(mir, interner));
    dump.module(ownership_args::STAGE, mir, interner);
    let layouts = mir.layouts.clone();
    let holds = rc::lifetime::held_defs(&mir.intrinsics, &mir.imports);
    module_stage("borrowed-result", || {
        for f in mir.functions.iter_mut().chain(&mut mir.polls) {
            crate::verify::borrowed_result::prepare(
                f,
                interner,
                &layouts,
                &crate::analysis::effects::ModRefTable::default(),
            );
        }
    });
    let mut cache = cache.and_then(|cache| {
        let session = module_stage("ownership-digests", || cache.begin(mir, interner))?;
        Some((cache, session))
    });
    let modref = module_stage("modref", || match &mut cache {
        Some((cache, session)) => cache.modref(session, mir, interner),
        None => crate::analysis::effects::ModRefTable::compute(mir, interner),
    });
    // Each function's insertion reads only shared tables, so functions run together and keep
    // their order.
    module_stage(MirPass::name(&RcInsertion), || {
        use rayon::prelude::*;
        let insert = |f: &mut MirFunction| {
            RcInsertion::run_with_layouts(f, interner, &layouts, &holds, &modref);
        };
        match cache {
            Some((cache, session)) => {
                cache.insert(session, mir, (interner, &layouts, &modref), &holds, insert)
            }
            None => mir
                .functions
                .par_iter_mut()
                .chain(mir.polls.par_iter_mut())
                .for_each(insert),
        }
    });
    dump.module(MirPass::name(&RcInsertion), mir, interner);
    mir.ownership_prepared = true;
    if crate::verify::enabled() {
        crate::verify::assert_inserted_tokens(mir, interner);
    }
}

fn module_stage<T>(pass: &'static str, run: impl FnOnce() -> T) -> T {
    let _stage = tracing::info_span!("module_pass", pass).entered();
    run()
}

/// Keep the ABI and ownership lowering shared with production builds so the result is executable.
pub fn prepare_reference_module(mir: &mut Mir, interner: &TypeInterner, dump: &mut MirDump) {
    prepare_ownership(mir, interner, dump, None);
    crate::verify::assert_inserted_tokens(mir, interner);
    crate::verify::assert_module(mir, interner);
}

pub fn prepare_debug_module(
    mir: &mut Mir,
    interner: &TypeInterner,
    dump: &mut MirDump,
    cache: Option<&mut OwnershipCache>,
) {
    prepare_ownership(mir, interner, dump, cache);
    module_stage(value_borrow::STAGE, || value_borrow::run(mir, interner));
    module_stage("verify-tokens", || {
        crate::verify::assert_inserted_tokens(mir, interner)
    });
    module_stage("verify", || crate::verify::assert_module(mir, interner));
}

/// Runs `pipeline` over every function and `poll_pipeline` over every async poll body, then
/// reports the [`STAGE_FIXPOINT`] snapshot.
pub fn run_function_pipelines(
    mir: &mut Mir,
    interner: &TypeInterner,
    pipeline: &PassManager,
    poll_pipeline: &PassManager,
    dump: &mut MirDump,
) {
    // Per-function passes only read the interner and layouts, so they can run together. Results
    // stay in function order. A dump is sequential so its trace order does not depend on threads.
    if dump.is_active() {
        for f in &mut mir.functions {
            pipeline.run_layouts_dumped(f, interner, &mir.layouts, dump);
        }
        for p in &mut mir.polls {
            poll_pipeline.run_layouts_dumped(p, interner, &mir.layouts, dump);
        }
    } else {
        use rayon::prelude::*;
        // The shipped pipelines are stateless unit structs. `PassManager` is not `Sync` because a
        // test pass may hold `Rc`, and those pipelines never reach this branch (they call
        // `PassManager::run` on one function). Sharing the reference across function threads is
        // sound for the pipelines this function is called with.
        struct Share<'a>(&'a PassManager);
        // SAFETY: see the comment above. The reference is only used to call `&self` pass methods,
        // and those passes do not share interior mutable state.
        unsafe impl Send for Share<'_> {}
        unsafe impl Sync for Share<'_> {}
        impl Share<'_> {
            fn run(
                &self,
                func: &mut MirFunction,
                interner: &TypeInterner,
                layouts: &dream_hir::LayoutTable,
            ) {
                self.0
                    .run_layouts_dumped(func, interner, layouts, &mut MirDump::disabled());
            }
        }
        let layouts = &mir.layouts;
        let pipeline = Share(pipeline);
        let poll_pipeline = Share(poll_pipeline);
        mir.functions.par_iter_mut().for_each(|f| {
            pipeline.run(f, interner, layouts);
        });
        mir.polls.par_iter_mut().for_each(|p| {
            poll_pipeline.run(p, interner, layouts);
        });
    }
    dump.module(STAGE_FIXPOINT, mir, interner);
}

/// After per-function opts, give objects that never outlive their frame stack storage
/// ([`frame_alloc`]). Invalid ownership or allocation regions are compiler bugs; final MIR is then
/// checked by [`crate::verify`] in debug builds of the compiler, or when `DREAM_VERIFY_MIR=1`.
pub fn run_late_module_passes(mir: &mut Mir, interner: &TypeInterner, dump: &mut MirDump) {
    let _ = read_loans::run(mir, interner);
    dump.module(read_loans::STAGE, mir, interner);
    // Scalar replacement and CFG cleanup expose container owners that the earlier
    // post-inline analysis could not prove live across an interface call.
    let _ = rc::held::run(mir, interner);
    dump.module(rc::held::STAGE, mir, interner);
    let _ = value_borrow::run(mir, interner);
    dump.module(value_borrow::STAGE, mir, interner);
    let panics = value_borrow::panic_defs(mir);
    for f in &mut mir.functions {
        if !borrowed_fields::run(f, interner, &panics) {
            continue;
        }
        let mut analyses = FunctionAnalyses::default();
        GlobalProp.transform(f, interner, &mir.layouts, &mut analyses);
        Sccp.transform(f, interner, &mir.layouts, &mut analyses);
        SimplifyCfg.transform(f, interner, &mir.layouts, &mut analyses);
        Dce.transform(f, interner, &mir.layouts, &mut analyses);
        analyses.invalidate();
        StrCursor.transform(f, interner, &mir.layouts, &mut analyses);
    }
    dump.module("borrowed-fields", mir, interner);
    loop_fields::run(mir, interner);
    dump.module("loop-fields", mir, interner);
    let _ = rc::elide_proven(mir, interner);
    dump.module("rc-proven-elision", mir, interner);
    let _ = frame_alloc::run(mir, interner);
    dump.module(frame_alloc::STAGE, mir, interner);
    construction::run(mir, interner);
    dump.module("construction", mir, interner);
    if crate::verify::enabled() {
        crate::verify::assert_module(mir, interner);
    }
}
