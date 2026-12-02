use super::*;

impl Compiler {
    pub(super) fn optimize_mir(
        &self,
        mut mir: dream_mir::Mir,
        interner: &dream_types::TypeInterner,
        dump: &mut dream_mir::passes::MirDump,
        ownership: Option<&mut dream_mir::ownership_cache::OwnershipCache>,
    ) -> dream_mir::Mir {
        mir.profile = self.profile();
        mir.optimize_for_size = matches!(
            self.effective_optimize(),
            Some(OptLevel::Size | OptLevel::SizeAggressive)
        );
        mir.perf_symbols = self.perf_symbols;
        mir.executable = matches!(
            self.output_kind,
            crate::driver::output::OutputKind::Executable
        );
        if self.reference_mir {
            dream_mir::passes::prepare_reference_module(&mut mir, interner, dump);
            return mir;
        }
        {
            let _phase = tracing::info_span!("compile_phase", phase = "module_passes").entered();
            if self.profile().is_debug() {
                dream_mir::passes::prepare_debug_module(&mut mir, interner, dump, ownership);
            } else {
                dream_mir::passes::optimize_module_opts(
                    &mut mir,
                    interner,
                    !self.debug_info && !self.output_kind.is_library(),
                    dump,
                    ownership,
                );
            }
        }
        let pipeline = if self.profile().is_debug() {
            dream_mir::passes::PassManager::debug_pipeline(self.debug_info)
        } else {
            dream_mir::passes::PassManager::release_pipeline()
        };
        let poll_pipeline = if self.profile().is_debug() {
            dream_mir::passes::PassManager::new()
        } else {
            dream_mir::passes::PassManager::async_poll_pipeline()
        };

        {
            let _phase =
                tracing::info_span!("compile_phase", phase = "per_function_passes").entered();
            dream_mir::passes::run_function_pipelines(
                &mut mir,
                interner,
                &pipeline,
                &poll_pipeline,
                dump,
            );
        }
        {
            let _phase =
                tracing::info_span!("compile_phase", phase = "late_module_passes").entered();
            if !self.profile().is_debug() {
                dream_mir::passes::run_late_module_passes(&mut mir, interner, dump);
            }
            if self.profile().is_debug() || dream_mir::verify::enabled() {
                dream_mir::verify::assert_module(&mir, interner);
            }
        }
        mir
    }
}
