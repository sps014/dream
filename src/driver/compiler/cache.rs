use super::*;
use crate::driver::source_loader::input_hash;
use std::collections::BTreeMap;
use std::path::PathBuf;

const STAMP_HEADER: &str = "dream-build-cache-v7";

/// What a cached compile produced: either fresh output whose artifacts the caller records once its
/// own post-processing (native link, object emission) succeeds, or a verified earlier build.
#[derive(Debug)]
pub enum BuildOutcome {
    Built {
        stamp: Option<BuildStamp>,
        codegen_units: Vec<String>,
    },
    Cached(Vec<PathBuf>),
}

/// The key of a fresh build, written next to its output once every artifact exists.
#[derive(Debug)]
pub struct BuildStamp {
    path: PathBuf,
    key: blake3::Hash,
    request: blake3::Hash,
    inputs: Vec<(PathBuf, String)>,
    early: bool,
    warnings: Warnings,
}

/// Diagnostics a successful build printed, rendered both ways so a reuse prints exactly what the
/// fresh build would print for the current terminal.
#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize)]
struct Warnings {
    plain: String,
    color: String,
}

impl Warnings {
    fn replay(&self) {
        let text = if dream_diagnostics::color_enabled() {
            &self.color
        } else {
            &self.plain
        };
        eprint!("{text}");
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct StoredBuild {
    version: String,
    key: String,
    request: String,
    inputs: Vec<(PathBuf, String)>,
    early: bool,
    warnings: Warnings,
    artifacts: Vec<(PathBuf, String)>,
}

fn reuse(stored: &StoredBuild) -> Option<Vec<PathBuf>> {
    if stored.artifacts.is_empty() {
        return None;
    }
    let artifacts = stored
        .artifacts
        .iter()
        .map(|(path, hash)| {
            (blake3::hash(&fs::read(path).ok()?).to_hex().as_str() == hash).then(|| path.clone())
        })
        .collect::<Option<Vec<_>>>()?;
    stored.warnings.replay();
    Some(artifacts)
}

impl BuildStamp {
    pub(super) fn with_warnings(
        mut self,
        diagnostics: &DiagnosticBag,
        file_contents: &std::collections::HashMap<String, String>,
    ) -> Self {
        if !diagnostics.diagnostics.is_empty() {
            let render = |color| {
                format_diagnostics(
                    diagnostics,
                    file_contents,
                    color,
                    Some(highlight_dream_line),
                )
            };
            self.warnings = Warnings {
                plain: render(false),
                color: render(true),
            };
        }
        self
    }

    pub fn store(&self, artifacts: &[PathBuf]) {
        let result = || -> Option<()> {
            if self
                .inputs
                .iter()
                .any(|(path, hash)| input_hash(path).as_ref() != Some(hash))
            {
                return None;
            }
            let artifacts = artifacts
                .iter()
                .map(|path| {
                    Some((
                        path.clone(),
                        blake3::hash(&fs::read(path).ok()?).to_hex().to_string(),
                    ))
                })
                .collect::<Option<Vec<_>>>()?;
            if artifacts.is_empty() {
                return None;
            }
            let stored = StoredBuild {
                version: STAMP_HEADER.into(),
                key: self.key.to_hex().to_string(),
                request: self.request.to_hex().to_string(),
                inputs: self.inputs.clone(),
                early: self.early,
                warnings: self.warnings.clone(),
                artifacts,
            };
            let bytes = serde_json::to_vec(&stored).ok()?;
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let nonce = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let partial = self.path.with_extension(format!(
                "dream-cache.{}.{}.partial",
                std::process::id(),
                nonce
            ));
            let mut file = fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&partial)
                .ok()?;
            use std::io::Write;
            let published = file
                .write_all(&bytes)
                .and_then(|()| file.sync_all())
                .and_then(|()| fs::rename(&partial, &self.path));
            if published.is_err() {
                let _ = fs::remove_file(partial);
                return None;
            }
            Some(())
        };
        if result().is_none() {
            let _ = fs::remove_file(&self.path);
        }
    }

    pub(super) fn lookup(&self) -> Option<Vec<PathBuf>> {
        let stored: StoredBuild = serde_json::from_slice(&fs::read(&self.path).ok()?).ok()?;
        if stored.version != STAMP_HEADER || stored.key != self.key.to_hex().as_str() {
            return None;
        }
        if stored
            .inputs
            .iter()
            .any(|(path, hash)| input_hash(path).as_ref() != Some(hash))
        {
            return None;
        }
        reuse(&stored)
    }
}

impl Compiler {
    pub(super) fn early_build_lookup(
        &self,
        main_file_path: &str,
        out_path: &str,
    ) -> Option<Vec<PathBuf>> {
        if self.virtual_entry.is_some()
            || self.emit_mir.is_some()
            || self.opt_remarks
            || !self.toolchain_config.compiler_environment.is_empty()
        {
            return None;
        }
        let stored: StoredBuild = serde_json::from_slice(
            &fs::read(Path::new(out_path).with_extension("dream-cache")).ok()?,
        )
        .ok()?;
        if stored.version != STAMP_HEADER || !stored.early {
            return None;
        }
        let key = self.request_key(self.build_cache.as_deref()?, main_file_path, out_path)?;
        if stored.request != key.to_hex().as_str()
            || stored
                .inputs
                .iter()
                .any(|(path, hash)| input_hash(path).as_ref() != Some(hash))
        {
            return None;
        }
        reuse(&stored)
    }

    fn request_key(
        &self,
        link_key: &str,
        main_file_path: &str,
        out_path: &str,
    ) -> Option<blake3::Hash> {
        let mut hash = blake3::Hasher::new();
        let mut field = |label: &str, value: &[u8]| {
            hash.update(&(label.len() as u64).to_le_bytes());
            hash.update(label.as_bytes());
            hash.update(&(value.len() as u64).to_le_bytes());
            hash.update(value);
        };
        field("header", STAMP_HEADER.as_bytes());
        let identities = self.toolchain_config.tool_identity_cache_root();
        let tool_identity =
            |path: &Path| crate::driver::rt_stamp::persistent_tool_identity(path, &identities);
        let exe = std::env::current_exe().ok()?;
        field("compiler", tool_identity(&exe)?.as_bytes());
        field(
            "runtime",
            crate::driver::rt_stamp::persistent_content_fingerprint(
                crate::driver::rt_stamp::files_under(&self.toolchain_config.runtime_c),
                &identities,
            )
            .as_bytes(),
        );
        if !self.runtimes.is_empty() {
            field(
                "js-runtime",
                crate::driver::rt_stamp::content_fingerprint(crate::driver::rt_stamp::files_under(
                    &crate::driver::js_runtime::runtime_src_dir(),
                ))
                .as_bytes(),
            );
        }
        let options = format!(
            "{:?}|{}|{}|{}|{:?}|{:?}|{:?}|{:?}|{:?}|{}|{:?}|{}",
            self.target,
            self.profile.is_debug(),
            self.debug_info,
            self.perf_symbols,
            self.optimize,
            self.generator_stage,
            self.runtimes,
            self.cfg_symbols().key(),
            self.crate_type,
            self.opt_ir,
            self.output_kind,
            self.raw_ir_intermediate,
        );
        field("options", options.as_bytes());
        if self.reference_mir {
            field("reference-mir", b"true");
        }
        field("link", link_key.as_bytes());
        let toolchain = &self.toolchain_config;
        field("toolchain", toolchain.fingerprint().as_bytes());
        #[cfg(feature = "native")]
        {
            let spec = self.target.spec();
            let tools = crate::execution::llvm::resolve_llvm(toolchain).ok()?;
            if spec.is_apple() {
                field(
                    "resolved-sdk",
                    format!(
                        "{:?}",
                        crate::execution::llvm::runtime::sysroot_args(toolchain, spec)
                    )
                    .as_bytes(),
                );
            }
            let mut paths = [
                "opt",
                "llc",
                "llvm-link",
                "llvm-dis",
                "clang",
                "llvm-ar",
                "llvm-rc",
            ]
            .map(|name| tools.tool(name))
            .to_vec();
            if !spec.capabilities.linear_memory {
                let linker =
                    crate::execution::native::driver::Linker::resolve(&tools, spec).ok()?;
                paths.extend(linker.executables().map(std::path::Path::to_path_buf));
                let directories = if spec.can_link_on_host() {
                    toolchain.host_library_dirs()
                } else {
                    vec![toolchain.targets.join(spec.triple.to_string()).join("lib")]
                };
                for dir in directories {
                    for capability in dream_abi::host_capability::HostCapability::ALL {
                        paths.push(dir.join(capability.library_name(spec)));
                        if spec.is_windows() {
                            paths.push(dir.join(capability.import_library_name(spec)));
                        }
                    }
                }
            }
            field(
                "resolved-tools",
                format!(
                    "{:?}",
                    paths
                        .iter()
                        .map(|path| (path, tool_identity(path)))
                        .collect::<Vec<_>>()
                )
                .as_bytes(),
            );
        }
        let env: BTreeMap<String, String> = std::env::vars()
            .filter(|(name, _)| name.starts_with("DREAM_"))
            .collect();
        field("env", format!("{env:?}").as_bytes());
        field(
            "cwd",
            std::env::current_dir().ok()?.as_os_str().as_encoded_bytes(),
        );
        field("entry", main_file_path.as_bytes());
        field("output", out_path.as_bytes());
        let manifest = dream_abi::project::find_project_root(Path::new(main_file_path))
            .and_then(|root| fs::read(root.join(dream_abi::project::MANIFEST_FILE_NAME)).ok())
            .unwrap_or_default();
        field("manifest", &manifest);
        Some(hash.finalize())
    }

    /// The stamp for this build, or `None` when an input the key cannot see takes part: native C
    /// or C++ sets compile files outside the module graph, and MIR dumps are side outputs.
    pub(super) fn build_stamp(
        &self,
        link_key: &str,
        loaded: &load::LoadedProgram<'_>,
        modules: &[dream_sema::module_graph::ModuleHashes],
        main_file_path: &str,
        out_path: &str,
    ) -> Option<BuildStamp> {
        if self.opt_remarks
            || self.emit_mir.is_some()
            || !self.toolchain_config.compiler_environment.is_empty()
            || !loaded.native_graph.sets.is_empty()
            || !loaded.cpp_bridge.is_empty()
            || loaded.acc.untracked_generator_inputs
        {
            return None;
        }
        let request = self.request_key(link_key, main_file_path, out_path)?;
        let mut hash = blake3::Hasher::new();
        hash.update(request.as_bytes());
        let mut field = |label: &str, value: &[u8]| {
            hash.update(label.as_bytes());
            hash.update(&(value.len() as u64).to_le_bytes());
            hash.update(value);
        };
        for file in &loaded.graph.files {
            field("file", file.path.as_bytes());
            field("source", file.source.as_bytes());
        }
        for module in modules {
            field("module", &module.cache_key());
        }
        for (name, bytes) in &loaded.graph.embedded_assets {
            field("embedded-asset-name", name.as_bytes());
            field("embedded-asset-bytes", bytes);
        }
        for (id, by) in &loaded.graph.consumed {
            field("consumed-function", id.as_bytes());
            field("consumed-generator", by.generator.as_bytes());
        }
        for (path, contents) in &loaded.acc.published_artifacts {
            field("published-artifact", path.as_bytes());
            field("published-contents", contents);
        }

        let mut inputs = loaded.acc.resolution_inputs.clone();
        inputs.extend(loaded.acc.input_snapshots.keys().cloned());
        if !self.runtimes.is_empty() {
            let mut packages: Vec<&dream_stdlib::StdPackage> = Vec::new();
            for file in &loaded.graph.files {
                if let Some(package) = dream_stdlib::package_for_source(&file.path)
                    && package.web_assets.is_some()
                    && !packages.iter().any(|p| p.name == package.name)
                {
                    packages.push(package);
                }
            }
            for assets in packages.iter().filter_map(|p| p.web_assets) {
                let host = crate::driver::js_runtime::web_assets_dir(assets);
                for name in assets.files {
                    let path = host.join(name);
                    field("web-assets", input_hash(&path)?.as_bytes());
                    inputs.insert(path);
                }
            }
        }
        for file in &loaded.graph.files {
            let path = PathBuf::from(&file.path);
            if path.is_file() {
                inputs.insert(path);
            }
        }
        for ancestor in Path::new(main_file_path).parent()?.ancestors() {
            inputs.insert(ancestor.join("dream.toml"));
            inputs.insert(ancestor.join("dream.lock"));
            if ancestor.join("dream.toml").is_file() {
                break;
            }
        }
        let inputs = inputs
            .into_iter()
            .map(|path| {
                let hash = input_hash(&path)?;
                if let Some(snapshot) = loaded.acc.input_snapshots.get(&path)
                    && snapshot.as_ref() != Some(&hash)
                {
                    return None;
                }
                Some((path, hash))
            })
            .collect::<Option<Vec<_>>>()?;
        Some(BuildStamp {
            path: Path::new(out_path).with_extension("dream-cache"),
            key: hash.finalize(),
            request,
            inputs,
            early: !loaded.acc.has_c_imports
                && self.virtual_entry.is_none()
                && self.toolchain_config.compiler_environment.is_empty(),
            warnings: Warnings::default(),
        })
    }
}

#[cfg(all(test, feature = "native"))]
mod tests {
    use super::*;

    #[test]
    fn edit_after_source_load_cannot_publish_an_early_cache_hit() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("main.dream");
        let source = path.to_str().unwrap().to_owned();
        let output = directory.path().join("main.ll");
        let out = output.to_str().unwrap();
        let compiler = Compiler::new(Target::native()).with_build_cache(Some("test".into()));
        fs::write(&path, "fun main(): int { return 1; }").unwrap();
        let arenas = super::load::SourceArenas::default();
        let loaded = compiler
            .load_program(&source, &arenas, &mut DiagnosticBag::new(None))
            .unwrap();
        assert!(
            compiler
                .build_stamp("test", &loaded, &loaded.graph.module_hashes(), &source, out)
                .is_some()
        );

        fs::write(&path, "fun main(): int { return 2; }").unwrap();
        assert!(
            compiler
                .build_stamp("test", &loaded, &loaded.graph.module_hashes(), &source, out)
                .is_none()
        );
    }
}
