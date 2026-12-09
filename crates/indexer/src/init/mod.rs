//! `codebro init` — engineering fact population pipeline.
//!
//! Scans a workspace, parses source files with tree-sitter, and freezes the
//! results into the canonical [`FactsModel`], persisted to
//! `.codebro/facts.json`. The MCP server (`codebro serve`) reads this file;
//! without it, `engineering_facts` returns an empty store.
//!
//! Scope: workspace, packages, modules, symbols, tests, build targets,
//! package dependencies (from Cargo.toml), and cross-module relationship
//! facts inferred from symbol name co-occurrence.

#![allow(dead_code, unused_imports)] // deliberate product surface beyond current callers; revisit at legacy retirement
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use walkdir::WalkDir;

use crate::engineering_facts::{
    location::{Position, SourceLocation, Span},
    metadata::FactMetadataBuilder,
    FactsModel,
};
use crate::engineering_facts::{
    BuildTargetFact, BuildTargetId, BuildTargetKind, DependencyFact, DependencyId, DependencyKind,
    FactId, FactsBuilder, ModuleFact, ModuleId, PackageFact, PackageId, SymbolFact, SymbolId,
    SymbolKind, TestFact, TestId, Visibility, WorkspaceFact, WorkspaceId,
};

/// Run the population pipeline for a workspace root and persist the model.
pub mod cache;
pub mod engineering;
pub mod graph_edges;
pub mod repo_intel;

pub fn run(workspace_root: &Path) -> Result<()> {
    let root = workspace_root
        .canonicalize()
        .unwrap_or_else(|_| workspace_root.to_path_buf());
    let ws_name = root
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "workspace".to_string());

    tracing::info!("codebro init: scanning {}", root.display());

    let mut builder = FactsBuilder::new();
    let ws_id = WorkspaceId::new(format!("ws::{ws_name}"));

    // ── Workspace ────────────────────────────────────────────────────
    let mut ws = WorkspaceFact::new(ws_id.clone(), ws_name.clone());
    ws.root = Some(root.display().to_string());

    // ── Packages & build targets ─────────────────────────────────────
    let (packages, build_targets) = discover_packages(&root, &ws_id);

    // ── Source files ─────────────────────────────────────────────────
    let (files, skipped_file_cap) = discover_source_files(&root);

    // Incremental indexing is content-addressed: unchanged files reuse the
    // parse cache keyed by their content digest, so no previous-digest state
    // is needed here.
    let mut current_digests: std::collections::BTreeMap<String, String> = Default::default();
    let parse_cache_dir = root.join(".codebro/cache/parse");
    let (mut cache_hits, mut cache_misses) = (0usize, 0usize);

    // ── Modules & symbols ────────────────────────────────────────────
    let mut collected_modules: Vec<ModuleFact> = Vec::new();
    let mut collected_symbols: Vec<SymbolFact> = Vec::new();
    // Collect AST-derived calls and imports per file for relationship building.
    let mut all_calls: Vec<crate::intelligence::parser::ParseCall> = Vec::new();
    let mut all_imports: Vec<crate::intelligence::parser::ParseImport> = Vec::new();
    let mut impl_scopes: Vec<crate::impact::relationships::ImplScope> = Vec::new();
    // Tests are staged until relationship construction resolves the calls
    // each test makes; `tested` is then filled and the facts are added.
    let mut pending_tests: Vec<TestFact> = Vec::new();
    let mut collected_routes: Vec<SymbolFact> = Vec::new();
    let mut skipped_oversized: usize = 0;
    let mut skipped_total_bytes: usize = 0;
    let mut total_source_bytes: u64 = 0;
    let mut lang_stats: repo_intel::LangStats = Default::default();
    // Machine-generated "source" files that embed datasets (common in ML
    // repos: data.py with megabytes of array literals, bundled minified
    // bundles, snapshot dumps with a .js/.py extension) explode parse
    // memory and CPU for zero engineering value. Real hand-written source
    // stays far below this bound.
    let max_source_file_bytes = repo_intel::MAX_SOURCE_FILE_BYTES;
    let max_total_source_bytes = repo_intel::max_total_source_bytes();
    for file in &files {
        let rel = file
            .strip_prefix(&root)
            .unwrap_or(file)
            .to_string_lossy()
            .to_string();
        let Some(language) = crate::intelligence::parser::languages::language_from_extension(
            file.extension().and_then(|e| e.to_str()).unwrap_or(""),
        ) else {
            continue;
        };

        // Size gate before any read: one stat instead of loading the
        // whole file into memory just to reject it.
        let file_len = match std::fs::metadata(file) {
            Ok(meta) if meta.len() <= max_source_file_bytes => meta.len(),
            _ => {
                skipped_oversized += 1;
                continue;
            }
        };
        if total_source_bytes.saturating_add(file_len) > max_total_source_bytes {
            skipped_total_bytes += 1;
            continue;
        }

        let source = match std::fs::read_to_string(file) {
            Ok(s) => s,
            Err(_) => continue, // binary/unreadable: skip
        };
        total_source_bytes = total_source_bytes.saturating_add(file_len);

        let stat_entry = lang_stats.entry(language.to_string()).or_insert((0, 0));
        stat_entry.0 += 1;
        stat_entry.1 += source.lines().count() as u64;

        let content_digest = {
            use sha2::{Digest, Sha256};
            let mut hasher = Sha256::new();
            hasher.update(source.as_bytes());
            format!("{:x}", hasher.finalize())
        };
        current_digests.insert(rel.clone(), content_digest.clone());

        // Content-addressed parse cache: skip tree-sitting when an entry for
        // exactly this content already exists.
        let mut parsed = match cache::load(&parse_cache_dir, &content_digest, language) {
            Some(cached) => {
                cache_hits += 1;
                cached
            }
            None => {
                cache_misses += 1;
                let fresh =
                    crate::intelligence::parser::tree_sitter::parse_file(language, file, &source)
                        .with_context(|| format!("parse {} ({language})", file.display()))?;
                cache::store(&parse_cache_dir, &content_digest, language, &fresh);
                fresh
            }
        };

        // Owning package: first package that path-prefixes this file.
        let owner_pkg_id: Option<PackageId> =
            package_for_path(&root, file, &packages).map(|p| p.id.clone());

        // Module fact per file. The module name drops any supported source
        // extension (not just .rs — python/typescript files are first-class).
        let ext = file.extension().and_then(|e| e.to_str()).unwrap_or("");
        let stem = if ext.is_empty() {
            rel.clone()
        } else {
            rel.strip_suffix(&format!(".{ext}"))
                .unwrap_or(&rel)
                .to_string()
        };
        let module_name = stem.replace('/', "::");
        let mid = ModuleId::new(format!("mod::{}", rel));
        let mut mf = ModuleFact::new(mid.clone(), module_name);
        mf.package = owner_pkg_id.clone();
        mf.path = Some(rel.clone());
        mf.visibility = Visibility::Public;
        mf.location = SourceLocation::new()
            .with_workspace(ws_id.clone())
            .with_file(rel.clone());
        builder.add_module(mf.clone());
        collected_modules.push(mf);

        // `parsed` comes from the parse cache or a fresh parse (above).

        // The parser only knows the bare file name; rewrite call/import
        // locations to the workspace-relative path so caller resolution and
        // import resolution match symbol/module facts (which are keyed by
        // the relative path).
        for call in &mut parsed.calls {
            call.caller_file = rel.clone();
        }
        for imp in &mut parsed.import_targets {
            imp.file = rel.clone();
        }
        all_calls.extend(parsed.calls.iter().cloned());
        all_imports.extend(parsed.import_targets.iter().cloned());

        // HTTP/API route declarations become first-class Route symbols so
        // the impact engine can reason about them like any other symbol.
        let mut route_syms = graph_edges::route_symbols(&ws_id, &rel, language, &source);
        if !route_syms.is_empty() {
            collected_routes.append(&mut route_syms);
        }

        // Record impl block extents so method calls can be attributed to
        // their self type during relationship resolution.
        use crate::intelligence::parser::SymbolKind as P;
        for sym in &parsed.symbols {
            if matches!(sym.kind, P::Impl) && sym.name != "unknown" {
                impl_scopes.push(crate::impact::relationships::ImplScope {
                    file: rel.clone(),
                    start: sym.line_start,
                    end: sym.line_end,
                    type_name: sym.name.clone(),
                });
            }
        }

        for sym in parsed.symbols {
            let kind = map_symbol_kind(&sym.kind);
            // Uniqueness: same name can appear multiple times per file
            // (e.g. method `new` on many structs, a struct and its impl
            // block, or two anonymous functions on the same line). Kind and
            // line are not enough — anonymous symbols are all named
            // `unknown` and minified code packs several functions onto one
            // line — so the column of the declaration start is part of the
            // identity (#7).
            let sym_id = format!(
                "sym::{}::{}_{}@{}:{}",
                rel,
                sym.name,
                kind.as_str(),
                sym.line_start,
                sym.column_start
            );
            let mut sf = SymbolFact::new(SymbolId::new(sym_id.clone()), sym.name.clone(), kind);
            sf.module = Some(mid.clone());
            sf.visibility = map_visibility(sym.visibility.as_deref());
            sf.signature = sym.signature.clone();
            sf.location = SourceLocation::new()
                .with_workspace(ws_id.clone())
                .with_file(rel.clone())
                .with_point(sym.line_start, sym.column_start)
                .with_span(Span::new(
                    Position::new(sym.line_start, sym.column_start),
                    Position::new(sym.line_end, sym.column_end),
                ));
            if let Some(doc) = sym.doc_comment.as_deref() {
                sf.metadata = FactMetadataBuilder::new()
                    .description(doc)
                    .language(language)
                    .build();
            }
            builder.add_symbol(sf.clone());
            collected_symbols.push(sf);

            // Test detection: explicit markers first (rust `#[test]`-style
            // attributes, go `Test` prefix), falling back to the heuristic
            // MVP (test-ish names or files whose path mentions "test").
            let looks_like_test_file = rel.contains("test");
            let looks_like_test_fn = (sym.name.starts_with("test_") || sym.name.ends_with("_test"))
                && matches!(sym.kind, crate::intelligence::parser::SymbolKind::Function);
            if looks_like_test_file || looks_like_test_fn || sym.is_test {
                // Same identity rule as symbols (#7): include the column so
                // two tests declared on one line (or two anonymous
                // functions on one line) remain distinct.
                let test_id = format!(
                    "test::{}::{}_{}@{}:{}",
                    rel,
                    sym.name,
                    kind.as_str(),
                    sym.line_start,
                    sym.column_start
                );
                let mut tf = TestFact::new(TestId::new(test_id), sym.name.clone());
                tf.target = Some(crate::engineering_facts::FactId::Symbol(SymbolId::new(
                    sym_id.clone(),
                )));
                tf.location = Some(
                    SourceLocation::new()
                        .with_workspace(ws_id.clone())
                        .with_file(rel.clone())
                        .with_span(Span::new(
                            Position::new(sym.line_start, sym.column_start),
                            Position::new(sym.line_end, sym.column_end),
                        )),
                );
                pending_tests.push(tf);
            }
        }
    }

    // ── Assemble package/workspace references ────────────────────────
    let mut external_crates: Vec<DiscoveredPackage> = Vec::new();
    for pkg in &packages {
        let mut pf = PackageFact::new(pkg.id.clone(), pkg.name.clone());
        pf.workspace = Some(ws_id.clone());
        pf.language = Some(pkg.language.clone());
        pf.version = pkg.version.clone();
        let targets: Vec<BuildTargetId> = build_targets
            .iter()
            .filter(|b| b.package == Some(pkg.id.clone()))
            .map(|b| b.id.clone())
            .collect();
        pf.build_targets = targets;
        builder.add_package(pf);

        // Dependency links: source = this package, target = an external
        // crate package fact (created below so endpoints resolve).
        for dep in &pkg.dependencies {
            let target_id = PackageId::new(format!("pkg::{crate}::external", crate = dep.name));
            let dep_id = DependencyId::new(format!(
                "dep::{}->{}",
                pkg.id.as_str().trim_start_matches("pkg::"),
                dep.name
            ));
            let mut df = DependencyFact::new(
                dep_id,
                FactId::Package(pkg.id.clone()),
                FactId::Package(target_id.clone()),
            );
            df.kind = dep.kind;
            df.version_constraint = dep.version.clone();
            builder.add_dependency(df);

            external_crates.push(DiscoveredPackage {
                id: target_id,
                name: dep.name.clone(),
                version: dep.version.clone(),
                language: "unknown".to_string(),
                path: root.join("."),
                dependencies: Vec::new(),
            });
        }
    }
    // External crate stubs: package facts so dependency endpoints resolve
    // and the graph is queryable. Workspace = None (they are not part of
    // this project).
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for ext in &external_crates {
        if !seen.insert(ext.id.as_str().to_string()) {
            continue;
        }
        let mut ef = PackageFact::new(ext.id.clone(), ext.name.clone());
        ef.language = Some("unknown".to_string());
        ef.version = ext.version.clone();
        builder.add_package(ef);
    }

    for bt in &build_targets {
        builder.add_build_target(bt.clone());
    }
    ws.packages = packages.iter().map(|p| p.id.clone()).collect();

    // ── Repository intelligence surface ──────────────────────────────
    for fact in repo_intel::language_facts(&lang_stats) {
        builder.add_language(fact);
    }
    let pkg_deps: Vec<repo_intel::PackageDeps> = packages
        .iter()
        .filter(|p| !p.id.as_str().ends_with("::external"))
        .map(|p| repo_intel::PackageDeps {
            id: p.id.clone(),
            name: p.name.clone(),
            language: p.language.clone(),
            path: p.path.clone(),
            dep_names: p.dependencies.iter().map(|d| d.name.clone()).collect(),
        })
        .collect();
    for fact in repo_intel::framework_facts(&pkg_deps) {
        builder.add_framework(fact);
    }
    for fact in repo_intel::entry_point_facts(&root, &pkg_deps) {
        builder.add_entry_point(fact);
    }

    builder.add_workspace(ws);

    // ── Build cross-module relationship facts ────────────────────────
    let (rel_count, verified_call_edges) = crate::impact::relationships::build_relationships(
        &mut builder,
        &collected_modules,
        &collected_symbols,
        &all_calls,
        &all_imports,
        &impl_scopes,
    );
    if rel_count > 0 {
        eprintln!("  relationships: {rel_count}");
    }

    // ── Link tests to the symbols they exercise ───────────────────────
    // A verified call edge whose caller is the test's own function symbol
    // records the callee as exercised by that test (`TestFact.tested`),
    // giving impact analysis a direct change→test mapping. Sorted for
    // byte-identical determinism regardless of edge iteration order.
    {
        use std::collections::HashMap;
        let mut edges_by_caller: HashMap<&str, Vec<&crate::engineering_facts::FactId>> =
            HashMap::new();
        for (src, tgt) in &verified_call_edges {
            edges_by_caller.entry(src.as_str()).or_default().push(tgt);
        }
        for mut tf in pending_tests {
            if let Some(crate::engineering_facts::FactId::Symbol(owner)) = &tf.target {
                let mut tested: Vec<SymbolId> = edges_by_caller
                    .get(owner.as_str())
                    .map(|tgts| {
                        tgts.iter()
                            .filter_map(|t| match t {
                                crate::engineering_facts::FactId::Symbol(s) => Some(s.clone()),
                                _ => None,
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                tested.sort();
                tested.dedup();
                tf.tested = tested;
            }
            builder.add_test(tf);
        }
    }

    // ── Engineering dependency graph edges ───────────────────────────
    for sym in &collected_routes {
        builder.add_symbol(sym.clone());
    }
    {
        // Documentation references: docs become modules whose Documents
        // edges resolve to uniquely-named symbols. Collect+sort before capping
        // so the selected subset is deterministic across filesystems.
        let mut doc_candidates: Vec<(String, PathBuf)> = Vec::new();
        let max_doc_bytes = repo_intel::MAX_DOC_FILE_BYTES;
        let max_doc_files = repo_intel::max_doc_files();
        for entry in WalkDir::new(&root)
            .follow_links(false)
            .into_iter()
            .filter_entry(|e| !repo_intel::skip_walk_entry(e))
        {
            let Ok(entry) = entry else { continue };
            if !entry.file_type().is_file() || !graph_edges::is_doc_file(entry.path()) {
                continue;
            }
            let doc_rel = entry
                .path()
                .strip_prefix(&root)
                .unwrap_or(entry.path())
                .to_string_lossy()
                .to_string();
            doc_candidates.push((doc_rel, entry.path().to_path_buf()));
        }
        doc_candidates.sort_by(|a, b| a.0.cmp(&b.0));
        let skipped_docs_cap = doc_candidates.len().saturating_sub(max_doc_files);
        if skipped_docs_cap > 0 {
            doc_candidates.truncate(max_doc_files);
        }
        let mut docs: Vec<(String, String)> = Vec::new();
        for (doc_rel, path) in doc_candidates {
            if std::fs::metadata(&path)
                .map(|m| m.len())
                .unwrap_or(u64::MAX)
                > max_doc_bytes
            {
                continue;
            }
            let Ok(content) = std::fs::read_to_string(&path) else {
                continue;
            };
            let mid = ModuleId::new(format!("mod::{doc_rel}"));
            let mut mf = ModuleFact::new(mid, doc_rel.clone());
            mf.path = Some(doc_rel.clone());
            mf.visibility = Visibility::Public;
            mf.location = SourceLocation::new()
                .with_workspace(ws_id.clone())
                .with_file(doc_rel.clone());
            builder.add_module(mf);
            docs.push((doc_rel, content));
        }
        if skipped_docs_cap > 0 {
            eprintln!("  skipped:     {skipped_docs_cap} doc files (doc file cap)");
        }

        let mut symbols_by_name: std::collections::BTreeMap<String, Vec<String>> =
            Default::default();
        let mut all_syms: Vec<&SymbolFact> = collected_symbols.iter().collect();
        all_syms.extend(collected_routes.iter());
        for s in all_syms {
            symbols_by_name
                .entry(s.name.clone())
                .or_default()
                .push(s.id.as_str().to_string());
        }
        for edge in graph_edges::doc_reference_edges(&docs, &symbols_by_name, 50) {
            builder.add_relationship(edge);
        }

        // Configuration artifacts: package-scoped modules with Configures
        // edges, so manifests participate in the dependency graph.
        for pkg in packages
            .iter()
            .filter(|p| !p.id.as_str().ends_with("::external"))
        {
            let manifests: &[&str] = match pkg.language.as_str() {
                "rust" => &["Cargo.toml"],
                "go" => &["go.mod"],
                "javascript" | "typescript" => &["package.json"],
                "python" => &[
                    "pyproject.toml",
                    "setup.py",
                    "setup.cfg",
                    "requirements.txt",
                ],
                _ => &[],
            };
            for m in manifests {
                let abs = pkg.path.join(m);
                if !abs.is_file() {
                    continue;
                }
                let rel = abs
                    .strip_prefix(&root)
                    .unwrap_or(&abs)
                    .to_string_lossy()
                    .to_string();
                let (mf, edge) = graph_edges::config_module_and_edge(&ws_id, &rel, &pkg.id);
                builder.add_module(mf);
                builder.add_relationship(edge);
            }
        }
    }

    // Derive a deterministic architecture summary and the top modules by
    // symbol count from the collected data, before it is dropped.
    let arch_summary = architecture_summary(&collected_modules, &collected_symbols, packages.len());
    let top_modules = top_modules_by_symbols(&collected_modules, &collected_symbols, 8);

    // Drop intermediate collected data early — the builder now owns
    // all the facts. Keeping these vectors alive during serialization
    // would duplicate the symbol/call/import data in RAM.
    drop(collected_modules);
    drop(collected_symbols);
    drop(all_calls);
    drop(all_imports);
    drop(files);

    // Capture generation-time repository state for freshness comparison.
    let gen_state = codebro_core::RepoState::capture(&root);

    let model: FactsModel = builder.build();
    let model = model.with_schema_version(crate::engineering_facts::FACTS_SCHEMA_VERSION);
    let model = if let Some(state) = gen_state {
        model.with_generation_repo_state(state)
    } else {
        model
    };
    let model = model.with_file_digests(current_digests);

    // ── Persist ──────────────────────────────────────────────────────
    let codebro_dir = root.join(".codebro");
    std::fs::create_dir_all(&codebro_dir).context("create .codebro directory")?;
    let out = codebro_dir.join("facts.json");
    let bytes = serde_json::to_vec_pretty(&model).context("serialize facts model")?;
    // Atomic + durable: staged temp file, fsync, rename. A crash mid-write
    // can never truncate an existing facts store.
    crate::persistence::write_atomic(&out, &bytes).context("persist facts.json")?;

    // ── Refresh project identity ─────────────────────────────────────
    // Fill only what no one has authored yet: re-running init never
    // clobbers curated identity data (goals, constraints, decisions).
    let patterns = repo_intel::detect_patterns(&root, &pkg_deps, &lang_stats);
    match refresh_identity(&root, &ws_name, &arch_summary, &top_modules, &patterns) {
        Ok(true) => eprintln!("  identity:    refreshed"),
        Ok(false) => {}
        Err(e) => {
            tracing::warn!("identity refresh skipped: {e}");
            eprintln!("  identity:    refresh failed ({e})");
        }
    }

    let counts = model.counts();
    eprintln!("codebro init complete");
    eprintln!("  workspace:   {ws_name}");
    eprintln!("  packages:    {}", counts.packages);
    eprintln!("  modules:     {}", counts.modules);
    eprintln!("  symbols:     {}", counts.symbols);
    eprintln!("  tests:       {}", counts.tests);
    eprintln!("  build targets: {}", counts.build_targets);
    eprintln!("  dependencies: {}", counts.dependencies);
    eprintln!("  relationships: {}", counts.relationships);
    eprintln!("  references:    {}", counts.references);
    eprintln!("  languages:     {}", counts.languages);
    eprintln!("  frameworks:    {}", counts.frameworks);
    eprintln!("  entry points:  {}", counts.entry_points);
    eprintln!("  parse cache:   {cache_hits} reused, {cache_misses} parsed");
    if skipped_file_cap > 0 {
        eprintln!("  skipped:     {skipped_file_cap} source files (file count cap)");
    }
    if skipped_oversized > 0 {
        eprintln!(
            "  skipped:     {skipped_oversized} oversized source files (>{} KiB)",
            max_source_file_bytes / 1024
        );
    }
    if skipped_total_bytes > 0 {
        eprintln!("  skipped:     {skipped_total_bytes} source files (total byte cap)");
    }
    eprintln!("  facts file:  {}", out.display());

    Ok(())
}

/// Deterministic one-line architecture summary from collected facts.
///
/// Example: "359 modules in 24 source areas; primary areas by symbol
/// count: mcp (412), engineering_facts (388), intelligence (350)."
fn architecture_summary(
    modules: &[ModuleFact],
    symbols: &[SymbolFact],
    package_count: usize,
) -> String {
    // module id → workspace-relative path.
    let path_of: std::collections::HashMap<&ModuleId, &str> = modules
        .iter()
        .filter_map(|m| m.path.as_deref().map(|p| (&m.id, p)))
        .collect();

    // Symbols per source area: the directory component after `src/` (or
    // "(root)" for top-level files).
    let mut area_symbols: std::collections::BTreeMap<String, usize> =
        std::collections::BTreeMap::new();
    let mut area_modules: std::collections::BTreeMap<String, usize> =
        std::collections::BTreeMap::new();
    for m in modules {
        let area = source_area(m.path.as_deref().unwrap_or(""));
        *area_modules.entry(area).or_default() += 1;
    }
    for s in symbols {
        let area = s
            .module
            .as_ref()
            .and_then(|mid| path_of.get(mid).copied())
            .map(source_area)
            .unwrap_or_else(|| "(root)".to_string());
        *area_symbols.entry(area).or_default() += 1;
    }

    let mut ranked: Vec<(String, usize)> = area_symbols.into_iter().collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    // Entry-point noise ("src/main.rs" alone) should not crowd out real
    // source areas when there are any.
    if ranked.len() > 1 {
        ranked.retain(|(area, _)| area != "(root)");
    }
    let top: Vec<String> = ranked
        .iter()
        .take(3)
        .map(|(area, n)| format!("{area} ({n})"))
        .collect();

    format!(
        "{} modules across {} packages, organized into {} source areas; primary areas by symbol count: {}",
        modules.len(),
        package_count,
        area_modules.len(),
        if top.is_empty() {
            "none".to_string()
        } else {
            top.join(", ")
        }
    )
}

/// Source area for a workspace-relative file path: the first directory
/// component after an optional leading `src/`, else "(root)".
fn source_area(path: &str) -> String {
    let stripped = path.strip_prefix("src/").unwrap_or(path);
    match stripped.split_once('/') {
        Some((area, _)) => area.to_string(),
        None => "(root)".to_string(),
    }
}

/// Up to `limit` module paths ranked by contained symbol count
/// (descending; ties broken by path for determinism).
fn top_modules_by_symbols(
    modules: &[ModuleFact],
    symbols: &[SymbolFact],
    limit: usize,
) -> Vec<String> {
    let mut counts: std::collections::HashMap<&ModuleId, usize> = std::collections::HashMap::new();
    for s in symbols {
        if let Some(mid) = &s.module {
            *counts.entry(mid).or_default() += 1;
        }
    }
    let mut ranked: Vec<(&str, usize)> = modules
        .iter()
        .filter_map(|m| {
            let path = m.path.as_deref()?;
            let n = counts.get(&m.id).copied().unwrap_or(0);
            Some((path, n))
        })
        .collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    ranked
        .into_iter()
        .take(limit)
        .map(|(path, _)| path.to_string())
        .collect()
}

/// Refresh `.codebro/` project identity for the initialized workspace.
///
/// Deterministic surface inference fills only fields that are still empty,
/// so human- or agent-authored goals/constraints/decisions survive re-init.
/// Returns `Ok(true)` when changes were applied, `Ok(false)` when identity
/// was already complete.
fn refresh_identity(
    root: &Path,
    ws_name: &str,
    arch_summary: &str,
    top_modules: &[String],
    patterns: &[String],
) -> Result<bool> {
    use crate::project_identity::{IdentityChanges, ProjectIdentityUpdater};

    let inferred = crate::project_identity::infer_identity(root);

    let mut runtime = crate::project_identity::ProjectIdentityRuntime::new(root);
    let current = match runtime.load() {
        Ok(_) => runtime.snapshot(),
        Err(_) => {
            runtime.create_minimal(ws_name, primary_language(root))?;
            runtime.snapshot()
        }
    };

    let mut changes = IdentityChanges::new();
    if current.description.is_none() {
        changes.set_description = inferred.description;
    }
    if current.repository_url.is_none() {
        changes.set_repository_url = inferred.repository_url;
    }
    if current.build_system.is_none() {
        changes.set_build_system = inferred.build_system;
    }
    if current.package_manager.is_none() {
        changes.set_package_manager = inferred.package_manager;
    }
    if current.testing_framework.is_none() {
        changes.set_testing_framework = inferred.testing_framework;
    }
    for fw in inferred.frameworks {
        if !current.frameworks.contains(&fw) {
            changes.add_frameworks.push(fw);
        }
    }
    for file in inferred.important_files {
        if !current.important_files.contains(&file) {
            changes.add_important_files.push(file);
        }
    }
    if !arch_summary.is_empty()
        && machine_generated_summary(current.architecture_summary.as_deref())
    {
        changes.update_architecture_summary = Some(arch_summary.to_string());
    }
    for module in top_modules {
        if !current.known_modules.contains(module) {
            changes.add_modules.push(module.clone());
        }
    }
    for pattern in patterns {
        if !current.known_patterns.contains(pattern) && !changes.add_patterns.contains(pattern) {
            changes.add_patterns.push(pattern.clone());
        }
    }

    // Mined documentation content — human-authored text parsed verbatim
    // from the workspace's own docs, never guessed.
    for mined in &inferred.decisions {
        if current
            .engineering_decisions
            .iter()
            .any(|d| d.id == mined.id)
        {
            continue;
        }
        use crate::project_identity::DecisionStatus;
        let decision = crate::project_identity::EngineeringDecision::new(
            mined.id.clone(),
            mined.title.clone(),
            mined
                .description
                .clone()
                .unwrap_or_else(|| mined.title.clone()),
            Some(mined.source_file.clone()),
        );
        let status = match mined.status {
            "accepted" => DecisionStatus::Accepted,
            "deprecated" => DecisionStatus::Deprecated,
            "superseded" => DecisionStatus::Superseded,
            _ => DecisionStatus::Proposed,
        };
        changes.add_decisions.push(decision.with_status(status));
    }
    for convention in &inferred.conventions {
        if !current.coding_conventions.contains(convention)
            && !changes.add_conventions.contains(convention)
        {
            changes.add_conventions.push(convention.clone());
        }
    }
    for milestone in &inferred.milestones {
        if !current.recent_milestones.contains(milestone)
            && !changes.add_milestones.contains(milestone)
        {
            changes.add_milestones.push(milestone.clone());
        }
    }

    if changes.is_empty() {
        return Ok(false);
    }

    let mut updater = ProjectIdentityUpdater::new(root);
    match updater.update(&current, changes) {
        Some(result) if result.applied => Ok(true),
        Some(result) => Err(anyhow::anyhow!(
            "identity update rejected by validation: {:?}",
            result.diagnostics.validation_errors
        )),
        None => Ok(false),
    }
}

/// True when the existing summary was itself generated by this pipeline
/// (matches the deterministic template), so init may refresh it. Prose
/// summaries authored by humans or agents are never overwritten.
fn machine_generated_summary(existing: Option<&str>) -> bool {
    match existing {
        None => true,
        Some(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return true;
            }
            trimmed.contains(" modules across ")
                || trimmed.contains(" modules in ")
                || trimmed.starts_with("organized into ")
        }
    }
}

/// Primary language of the workspace based on which manifest exists.
fn primary_language(root: &Path) -> &'static str {
    if root.join("Cargo.toml").is_file() {
        "rust"
    } else if root.join("go.mod").is_file() {
        "go"
    } else if root.join("tsconfig.json").is_file()
        || root.join("package.json").is_file() && root.join("tsconfig.json").is_file()
    {
        "typescript"
    } else if root.join("package.json").is_file() {
        "javascript"
    } else if root.join("pyproject.toml").is_file()
        || root.join("setup.py").is_file()
        || root.join("setup.cfg").is_file()
        || root.join("requirements.txt").is_file()
    {
        "python"
    } else {
        "unknown"
    }
}

/// A single declared dependency (crate name + version constraint + kind).
struct DiscoveredDependency {
    name: String,
    version: Option<String>,
    kind: DependencyKind,
}

/// A lightweight package descriptor produced by manifest discovery.
struct DiscoveredPackage {
    id: PackageId,
    name: String,
    version: Option<String>,
    language: String,
    path: PathBuf,
    dependencies: Vec<DiscoveredDependency>,
}

/// Read `Cargo.toml` (Rust) or `go.mod` (Go) for the workspace root; fall
/// back to a single root-level package when no manifest is found.
/// Every directory in the tree carrying at least one supported manifest.
/// Deterministic order; skip-list shared with source discovery.
fn manifest_dirs(root: &Path) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    let max_manifest_dirs = repo_intel::max_manifest_dirs();
    for entry in WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| !repo_intel::skip_walk_entry(e))
    {
        let Ok(entry) = entry else { continue };
        if !entry.file_type().is_file() {
            continue;
        }
        let is_manifest = matches!(
            entry.file_name().to_string_lossy().as_ref(),
            "Cargo.toml"
                | "go.mod"
                | "package.json"
                | "pyproject.toml"
                | "setup.py"
                | "setup.cfg"
                | "requirements.txt"
        );
        if is_manifest {
            if let Some(parent) = entry.path().parent() {
                dirs.push(parent.to_path_buf());
                if dirs.len() >= max_manifest_dirs {
                    break;
                }
            }
        }
    }
    dirs.sort();
    dirs.dedup();
    dirs
}

fn scoped_package_id(rel: &str, name: &str) -> PackageId {
    if rel.is_empty() {
        PackageId::new(format!("pkg::{name}"))
    } else {
        PackageId::new(format!("pkg::{rel}::{name}"))
    }
}

fn scoped_build_target_id(rel: &str, kind: &str, name: &str) -> BuildTargetId {
    if rel.is_empty() {
        BuildTargetId::new(format!("build::{kind}::{name}"))
    } else {
        BuildTargetId::new(format!("build::{rel}::{kind}::{name}"))
    }
}

fn discover_packages(
    root: &Path,
    ws_id: &WorkspaceId,
) -> (Vec<DiscoveredPackage>, Vec<BuildTargetFact>) {
    let mut packages: Vec<DiscoveredPackage> = Vec::new();
    let mut build_targets: Vec<BuildTargetFact> = Vec::new();

    // Scan every manifest-bearing directory (workspace members, monorepo
    // packages, nested services). Priority per directory: Cargo > Go >
    // Node > Python.
    for dir in manifest_dirs(root) {
        let rel = dir
            .strip_prefix(root)
            .unwrap_or(&dir)
            .to_string_lossy()
            .replace('\\', "/");
        let parsed = if dir.join("Cargo.toml").is_file() {
            parse_cargo_package(&dir, ws_id, &rel)
        } else if dir.join("go.mod").is_file() {
            parse_go_package(&dir, ws_id, &rel)
        } else if dir.join("package.json").is_file() {
            parse_node_package(&dir, ws_id, &rel)
        } else if dir.join("pyproject.toml").is_file()
            || dir.join("setup.py").is_file()
            || dir.join("setup.cfg").is_file()
            || dir.join("requirements.txt").is_file()
        {
            parse_python_package(&dir, ws_id, &rel)
        } else {
            None
        };
        if let Some((pkg, mut targets)) = parsed {
            packages.push(pkg);
            build_targets.append(&mut targets);
        }
    }
    if !packages.is_empty() {
        return (packages, build_targets);
    }

    // Fallback: a single unnamed root package.
    let name = root
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "root".to_string());
    let id = scoped_package_id("", &name);
    let fallback_language = primary_language(root).to_string();
    let mut fallback_target = BuildTargetFact::new(
        scoped_build_target_id("", "bin", &name),
        name.clone(),
        BuildTargetKind::Binary,
    );
    fallback_target.language = Some(fallback_language.clone());
    fallback_target.package = Some(id.clone());

    (
        vec![DiscoveredPackage {
            id,
            name,
            version: None,
            language: fallback_language,
            path: root.to_path_buf(),
            dependencies: Vec::new(),
        }],
        vec![fallback_target],
    )
}

/// Parse a Cargo manifest into a package plus bin/lib targets.
fn parse_cargo_package(
    root: &Path,
    _ws_id: &WorkspaceId,
    rel: &str,
) -> Option<(DiscoveredPackage, Vec<BuildTargetFact>)> {
    let text = std::fs::read_to_string(root.join("Cargo.toml")).ok()?;
    let value: toml::Value = text.parse().ok()?;

    let package = value.get("package")?;
    let name = package.get("name")?.as_str()?.to_string();
    let version = package
        .get("version")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let id = scoped_package_id(rel, &name);

    let mut targets = Vec::new();

    // Library target: [lib] or implicit src/lib.rs.
    if root.join("src/lib.rs").exists() {
        let lib_name = value
            .get("lib")
            .and_then(|l| l.get("name"))
            .and_then(|n| n.as_str())
            .unwrap_or(&name)
            .to_string();
        let mut t = BuildTargetFact::new(
            scoped_build_target_id(rel, "lib", &lib_name),
            lib_name,
            BuildTargetKind::Library,
        );
        t.package = Some(id.clone());
        t.language = Some("rust".to_string());
        targets.push(t);
    }

    // Binary targets: [[bin]] entries, or the implicit src/main.rs binary
    // only when no explicit [[bin]] section exists (Cargo infers main.rs as
    // a binary named after the package when [[bin]] is absent; when it is
    // present, the explicit entries are authoritative).
    let explicit_bins = value.get("bin").and_then(|b| b.as_array());
    if root.join("src/main.rs").exists() && explicit_bins.is_none() {
        let mut t = BuildTargetFact::new(
            scoped_build_target_id(rel, "bin", &name),
            name.clone(),
            BuildTargetKind::Binary,
        );
        t.package = Some(id.clone());
        t.language = Some("rust".to_string());
        targets.push(t);
    }
    if let Some(bins) = explicit_bins {
        for bin in bins {
            let bin_name = bin
                .get("name")
                .and_then(|n| n.as_str())
                .unwrap_or(&name)
                .to_string();
            let mut t = BuildTargetFact::new(
                scoped_build_target_id(rel, "bin", &bin_name),
                bin_name,
                BuildTargetKind::Binary,
            );
            t.package = Some(id.clone());
            t.language = Some("rust".to_string());
            targets.push(t);
        }
    }

    // Test targets: [test] entries.
    if let Some(tests) = value.get("test").and_then(|t| t.as_array()) {
        for t in tests {
            let test_name = t
                .get("name")
                .and_then(|n| n.as_str())
                .unwrap_or("test")
                .to_string();
            let mut bt = BuildTargetFact::new(
                scoped_build_target_id(rel, "test", &test_name),
                test_name,
                BuildTargetKind::Test,
            );
            bt.package = Some(id.clone());
            bt.language = Some("rust".to_string());
            targets.push(bt);
        }
    }

    if targets.is_empty() {
        // Unknown target shape: still register the package with a generic target.
        let mut t = BuildTargetFact::new(
            scoped_build_target_id(rel, "bin", &name),
            name.clone(),
            BuildTargetKind::Unknown,
        );
        t.package = Some(id.clone());
        t.language = Some("rust".to_string());
        targets.push(t);
    }

    // ── Dependencies ──────────────────────────────────────────────────
    // [dependencies] + [dev-dependencies] + [build-dependencies].
    let mut dependencies: Vec<DiscoveredDependency> = Vec::new();
    for (section, kind) in [
        ("dependencies", DependencyKind::Direct),
        ("dev-dependencies", DependencyKind::Dev),
        ("build-dependencies", DependencyKind::Build),
    ] {
        let Some(table) = value.get(section).and_then(|v| v.as_table()) else {
            continue;
        };
        for (dep_name, dep_value) in table {
            // Simple form: `serde = "1"` or `serde = { version = "1", optional = true }`.
            let (version, optional) = match dep_value {
                toml::Value::String(v) => (Some(v.clone()), false),
                toml::Value::Table(t) => (
                    t.get("version")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string()),
                    t.get("optional").and_then(|v| v.as_bool()).unwrap_or(false),
                ),
                _ => (None, false),
            };
            let effective_kind = if optional {
                DependencyKind::Optional
            } else {
                kind
            };
            // The same crate may appear in several sections (e.g.
            // [dependencies] and [dev-dependencies]). The dependency id is
            // keyed by name only, so keep one entry — the most product-
            // relevant kind wins (direct > build > dev).
            if let Some(existing) = dependencies.iter_mut().find(|d| d.name == *dep_name) {
                let rank = |k: DependencyKind| match k {
                    DependencyKind::Direct => 0,
                    DependencyKind::Build => 1,
                    _ => 2,
                };
                if rank(effective_kind) < rank(existing.kind) {
                    existing.kind = effective_kind;
                    existing.version = version;
                }
                continue;
            }
            dependencies.push(DiscoveredDependency {
                name: dep_name.clone(),
                version,
                kind: effective_kind,
            });
        }
    }

    Some((
        DiscoveredPackage {
            id,
            name,
            version,
            language: "rust".to_string(),
            path: root.to_path_buf(),
            dependencies,
        },
        targets,
    ))
}

/// Parse a Go `go.mod` into a package plus a single binary target and its
/// dependencies. Direct and `// indirect` requires are distinguished.
fn parse_go_package(
    root: &Path,
    _ws_id: &WorkspaceId,
    rel: &str,
) -> Option<(DiscoveredPackage, Vec<BuildTargetFact>)> {
    let text = std::fs::read_to_string(root.join("go.mod")).ok()?;
    let module = text
        .lines()
        .find(|l| l.trim_start().starts_with("module "))
        .and_then(|l| l.split_whitespace().nth(1))
        .map(|s| s.to_string())?;
    let name = module.rsplit('/').next().unwrap_or(&module).to_string();
    let id = scoped_package_id(rel, &name);

    let mut target = BuildTargetFact::new(
        scoped_build_target_id(rel, "bin", &name),
        name.clone(),
        BuildTargetKind::Binary,
    );
    target.package = Some(id.clone());
    target.language = Some("go".to_string());

    // Dependencies: lines inside `require (` blocks, `name version [// indirect]`.
    let mut dependencies: Vec<DiscoveredDependency> = Vec::new();
    let mut in_require = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed == "require (" {
            in_require = true;
            continue;
        }
        if in_require && trimmed == ")" {
            in_require = false;
            continue;
        }
        if in_require && !trimmed.is_empty() && !trimmed.starts_with("//") {
            let mut parts = trimmed.split_whitespace();
            if let (Some(dep), Some(_ver)) = (parts.next(), parts.next()) {
                let indirect = trimmed.contains("// indirect");
                dependencies.push(DiscoveredDependency {
                    name: dep.to_string(),
                    version: None,
                    kind: if indirect {
                        DependencyKind::Transitive
                    } else {
                        DependencyKind::Direct
                    },
                });
            }
        }
    }

    Some((
        DiscoveredPackage {
            id,
            name,
            version: None,
            language: "go".to_string(),
            path: root.to_path_buf(),
            dependencies,
        },
        vec![target],
    ))
}

/// Parse a Node `package.json` into a package plus a binary target and its
/// dependencies. `dependencies` map to Direct, `devDependencies` to Dev.
fn parse_node_package(
    root: &Path,
    _ws_id: &WorkspaceId,
    rel: &str,
) -> Option<(DiscoveredPackage, Vec<BuildTargetFact>)> {
    let text = std::fs::read_to_string(root.join("package.json")).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    let name = value.get("name")?.as_str()?.to_string();
    let version = value
        .get("version")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let id = scoped_package_id(rel, &name);
    let language = primary_language(root).to_string();

    let mut target = BuildTargetFact::new(
        scoped_build_target_id(rel, "bin", &name),
        name.clone(),
        BuildTargetKind::Binary,
    );
    target.package = Some(id.clone());
    target.language = Some(language.clone());

    // Dependencies: flat name → version-range maps.
    let mut dependencies: Vec<DiscoveredDependency> = Vec::new();
    for (section, kind) in [
        ("dependencies", DependencyKind::Direct),
        ("devDependencies", DependencyKind::Dev),
    ] {
        if let Some(map) = value.get(section).and_then(|m| m.as_object()) {
            for dep in map.keys() {
                dependencies.push(DiscoveredDependency {
                    name: dep.clone(),
                    version: None,
                    kind,
                });
            }
        }
    }

    Some((
        DiscoveredPackage {
            id,
            name,
            version,
            language,
            path: root.to_path_buf(),
            dependencies,
        },
        vec![target],
    ))
}

/// Parse Python project metadata into a package plus a binary target and its
/// dependencies. Preference order: `pyproject.toml` ([project] table),
/// `setup.py`/`setup.cfg` (name/version only), `requirements.txt`
/// (requirement lines; extras and version specifiers are stripped).
fn parse_python_package(
    root: &Path,
    _ws_id: &WorkspaceId,
    rel: &str,
) -> Option<(DiscoveredPackage, Vec<BuildTargetFact>)> {
    // 1) pyproject.toml — PEP 621 [project] table.
    if let Ok(text) = std::fs::read_to_string(root.join("pyproject.toml")) {
        if let Ok(value) = text.parse::<toml::Value>() {
            if let Some(project) = value.get("project") {
                if let Some(name) = project.get("name").and_then(|n| n.as_str()) {
                    return Some(finish_python_package(
                        root,
                        rel,
                        name.to_string(),
                        project
                            .get("version")
                            .and_then(|v| v.as_str())
                            .map(|s| s.to_string()),
                        python_deps_from_iterable(
                            project
                                .get("dependencies")
                                .and_then(|d| d.as_array())
                                .map(|a| {
                                    a.iter()
                                        .filter_map(|s| s.as_str())
                                        .map(|s| s.to_string())
                                        .collect::<Vec<_>>()
                                })
                                .unwrap_or_default(),
                            DependencyKind::Direct,
                        ),
                        python_deps_from_iterable(
                            project
                                .get("optional-dependencies")
                                .and_then(|d| d.as_table())
                                .map(|m| {
                                    m.values()
                                        .filter_map(|a| a.as_array())
                                        .flat_map(|a| a.iter().filter_map(|s| s.as_str()))
                                        .map(|s| s.to_string())
                                        .collect::<Vec<_>>()
                                })
                                .unwrap_or_default(),
                            DependencyKind::Optional,
                        ),
                    ));
                }
            }
        }
    }

    // 2) setup.py / setup.cfg — name and (best-effort) install_requires.
    let setup_py = root.join("setup.py");
    let setup_cfg = root.join("setup.cfg");
    if setup_py.exists() || setup_cfg.exists() {
        let text = std::fs::read_to_string(&setup_py)
            .or_else(|_| std::fs::read_to_string(&setup_cfg))
            .ok()?;
        let name = extract_setup_name(&text)?;
        let deps = python_deps_from_iterable(
            extract_install_requires(&text)
                .into_iter()
                .map(|s| s.to_string())
                .collect::<Vec<_>>(),
            DependencyKind::Direct,
        );
        return Some(finish_python_package(
            root,
            rel,
            name,
            None,
            deps,
            Vec::new(),
        ));
    }

    // 3) requirements.txt — one requirement per line.
    if let Ok(text) = std::fs::read_to_string(root.join("requirements.txt")) {
        // A requirements file alone has no package name; use the directory.
        let name = root
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "root".to_string());
        let deps: Vec<String> = text
            .lines()
            .map(|l| l.trim())
            .filter(|l| !l.is_empty() && !l.starts_with('#') && !l.starts_with('-'))
            .map(|l| l.to_string())
            .collect();
        return Some(finish_python_package(
            root,
            rel,
            name,
            None,
            python_deps_from_iterable(deps, DependencyKind::Direct),
            Vec::new(),
        ));
    }

    None
}

/// Shared tail of Python discovery: build the package + binary target.
fn finish_python_package(
    root: &Path,
    rel: &str,
    name: String,
    version: Option<String>,
    direct: Vec<DiscoveredDependency>,
    optional: Vec<DiscoveredDependency>,
) -> (DiscoveredPackage, Vec<BuildTargetFact>) {
    let id = scoped_package_id(rel, &name);
    let mut target = BuildTargetFact::new(
        scoped_build_target_id(rel, "bin", &name),
        name.clone(),
        BuildTargetKind::Binary,
    );
    target.package = Some(id.clone());
    target.language = Some("python".to_string());

    let mut dependencies = direct;
    dependencies.extend(optional);

    (
        DiscoveredPackage {
            id,
            name,
            version,
            language: "python".to_string(),
            path: root.to_path_buf(),
            dependencies,
        },
        vec![target],
    )
}

/// Convert raw requirement strings ("requests>=2.0", "uvicorn[standard]")
/// into discovered dependencies by stripping extras/specifiers.
fn python_deps_from_iterable<I>(reqs: I, kind: DependencyKind) -> Vec<DiscoveredDependency>
where
    I: IntoIterator,
    I::Item: AsRef<str>,
{
    reqs.into_iter()
        .map(|req| req.as_ref().trim().to_string())
        .filter(|req| !req.is_empty() && !req.starts_with('#'))
        .map(|req| DiscoveredDependency {
            name: strip_requirement_specifier(&req),
            version: None,
            kind,
        })
        .collect()
}

/// "requests[async]>=2.31,<3" -> "requests"
fn strip_requirement_specifier(req: &str) -> String {
    let name: String = req
        .chars()
        .take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '-' || *c == '.')
        .collect();
    name
}

/// Best-effort `name="..."` extraction from setup.py/setup.cfg content.
fn extract_setup_name(text: &str) -> Option<String> {
    for line in text.lines() {
        let trimmed = line.trim();
        for prefix in ["name=", "name ="] {
            if let Some(rest) = trimmed.strip_prefix(prefix) {
                let value = rest.trim().trim_matches('"').trim_matches('\'').trim();
                if !value.is_empty() && value != "{" {
                    return Some(value.to_string());
                }
            }
        }
    }
    None
}

/// Best-effort `install_requires=[...]` list extraction from setup.py.
fn extract_install_requires(text: &str) -> Vec<&str> {
    let start = match text.find("install_requires") {
        Some(i) => i,
        None => return Vec::new(),
    };
    let open = match text[start..].find('[') {
        Some(o) => start + o,
        None => return Vec::new(),
    };
    let close = match text[open..].find(']') {
        Some(c) => open + c,
        None => return Vec::new(),
    };
    text[open + 1..close]
        .split(',')
        .map(|s| s.trim().trim_matches('"').trim_matches('\''))
        .filter(|s| !s.is_empty())
        .collect()
}

/// Find the first package whose root path prefixes `file`.
fn package_for_path<'a>(
    root: &Path,
    file: &Path,
    packages: &'a [DiscoveredPackage],
) -> Option<&'a DiscoveredPackage> {
    let rel = file.strip_prefix(root).ok()?;
    for pkg in packages {
        let pkg_rel = pkg.path.strip_prefix(root).unwrap_or(&pkg.path);
        if pkg_rel.as_os_str().is_empty() || rel.starts_with(pkg_rel) {
            return Some(pkg);
        }
    }
    packages.first()
}

/// Discover source files, skipping common build/vendor directories.
/// Returns (files, skipped_due_to_file_cap). Deterministic: collects,
/// sorts by path, then applies the file-count cap.
fn discover_source_files(root: &Path) -> (Vec<PathBuf>, usize) {
    discover_source_files_with_max(root, repo_intel::max_source_files())
}

fn discover_source_files_with_max(root: &Path, max_files: usize) -> (Vec<PathBuf>, usize) {
    let mut out = Vec::new();
    for entry in WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| !repo_intel::skip_walk_entry(e))
    {
        let Ok(entry) = entry else { continue };
        if !entry.file_type().is_file() {
            continue;
        }
        let ext = entry
            .path()
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("");
        if crate::intelligence::parser::languages::language_from_extension(ext).is_some() {
            out.push(entry.path().to_path_buf());
        }
    }
    out.sort();
    let max_files = max_files.max(1);
    let skipped_file_cap = out.len().saturating_sub(max_files);
    if skipped_file_cap > 0 {
        out.truncate(max_files);
    }
    (out, skipped_file_cap)
}

/// Map the parser's symbol kind onto the canonical facts model kind.
fn map_symbol_kind(kind: &crate::intelligence::parser::SymbolKind) -> SymbolKind {
    use crate::intelligence::parser::SymbolKind as P;
    match kind {
        P::Function => SymbolKind::Function,
        P::Method => SymbolKind::Method,
        P::Class => SymbolKind::Class,
        P::Struct => SymbolKind::Struct,
        P::Enum => SymbolKind::Enum,
        P::Trait => SymbolKind::Trait,
        P::Interface => SymbolKind::Interface,
        P::TypeAlias => SymbolKind::TypeAlias,
        P::Variable => SymbolKind::Variable,
        P::Constant => SymbolKind::Constant,
        P::Field => SymbolKind::Field,
        P::Parameter => SymbolKind::Parameter,
        P::Macro => SymbolKind::Macro,
        P::Constructor => SymbolKind::Constructor,
        P::Module => SymbolKind::Namespace,
        P::Import | P::Export => SymbolKind::Import,
        P::Impl => SymbolKind::Unknown,
    }
}

/// Map a parser visibility string onto the canonical model.
fn map_visibility(vis: Option<&str>) -> Visibility {
    match vis {
        Some("pub") => Visibility::Public,
        Some("pub(crate)") | Some("pub(super)") | Some("pub(in") => Visibility::Internal,
        Some("protected") => Visibility::Protected,
        Some("private") => Visibility::Private,
        _ => Visibility::Unknown,
    }
}

/// Load the persisted facts model for a workspace, if present and valid.
pub fn load_facts_model(root: &Path) -> Option<FactsModel> {
    let path = root.join(".codebro/facts.json");
    let bytes = std::fs::read(path).ok()?;
    FactsModel::from_json_slice(&bytes).ok()
}

fn sha256_hex(data: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(data);
    format!("{:x}", hasher.finalize())
}

/// The deterministic result of comparing repository state against the last
/// indexed state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FactsDiffReport {
    pub added: Vec<String>,
    pub modified: Vec<String>,
    pub deleted: Vec<String>,
    /// Modules whose source files changed.
    pub modules_affected: usize,
    /// Symbols defined inside affected files.
    pub symbols_affected: usize,
    /// Tests located inside affected files.
    pub tests_related: usize,
    /// True when the stored model predates per-file digests.
    pub digests_missing: bool,
}

impl std::fmt::Display for FactsDiffReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(
            f,
            "changed files: {} added, {} modified, {} deleted",
            self.added.len(),
            self.modified.len(),
            self.deleted.len()
        )?;
        for rel in &self.added {
            writeln!(f, "   + {rel}")?;
        }
        for rel in &self.modified {
            writeln!(f, "   ~ {rel}")?;
        }
        for rel in &self.deleted {
            writeln!(f, "   - {rel}")?;
        }
        if !self.added.is_empty() || !self.modified.is_empty() || !self.deleted.is_empty() {
            writeln!(f, "impact:")?;
            writeln!(f, "  - {} module(s) affected", self.modules_affected)?;
            writeln!(
                f,
                "  - {} symbol(s) defined in affected files",
                self.symbols_affected
            )?;
            writeln!(
                f,
                "  - {} test(s) located in affected files",
                self.tests_related
            )?;
        } else {
            writeln!(f, "  no changes since last index")?;
        }
        Ok(())
    }
}

/// Compare the current repository state against the last indexed state and
/// project the engineering impact. Deterministic: classification is by
/// content digest; impact numbers derive from the frozen fact store.
pub fn compute_facts_diff(root: &Path) -> Result<FactsDiffReport> {
    let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let model = load_facts_model(&root)
        .ok_or_else(|| anyhow::anyhow!("no facts store found; run `codebro init` first"))?;
    let previous: std::collections::BTreeMap<String, String> =
        model.file_digests().cloned().unwrap_or_default();

    // Current per-file digests over the same discovery rules init uses.
    let mut current: std::collections::BTreeMap<String, String> = Default::default();
    let (files, _skipped_file_cap) = discover_source_files(&root);
    for file in files {
        let Ok(source) = std::fs::read_to_string(&file) else {
            continue;
        };
        let rel = file
            .strip_prefix(&root)
            .unwrap_or(&file)
            .to_string_lossy()
            .to_string();
        current.insert(rel, sha256_hex(source.as_bytes()));
    }

    let mut added: Vec<&String> = Vec::new();
    let mut modified: Vec<&String> = Vec::new();
    let mut deleted: Vec<&String> = Vec::new();
    for (rel, digest) in &current {
        match previous.get(rel) {
            None => added.push(rel),
            Some(prev) if prev != digest => modified.push(rel),
            _ => {}
        }
    }
    for rel in previous.keys() {
        if !current.contains_key(rel) {
            deleted.push(rel);
        }
    }
    let digests_missing = previous.is_empty();

    // Impact projection over affected files (modified ∪ deleted ∪ added).
    let mut affected: Vec<String> = Vec::new();
    affected.extend(added.iter().map(|s| (*s).clone()));
    affected.extend(modified.iter().map(|s| (*s).clone()));
    affected.extend(deleted.iter().map(|s| (*s).clone()));
    affected.sort();
    affected.dedup();

    let modules_affected = model
        .modules()
        .iter()
        .filter(|m| {
            m.path
                .as_deref()
                .is_some_and(|p| affected.iter().any(|a| a == p))
        })
        .count();
    let symbols_affected = model
        .symbols()
        .iter()
        .filter(|s| {
            s.location
                .file
                .as_deref()
                .is_some_and(|f| affected.iter().any(|a| a == f))
        })
        .count();
    let tests_related = model
        .tests()
        .iter()
        .filter(|t| {
            t.location
                .as_ref()
                .and_then(|l| l.file.as_deref())
                .is_some_and(|f| affected.iter().any(|a| a == f))
        })
        .count();

    Ok(FactsDiffReport {
        added: added.into_iter().cloned().collect(),
        modified: modified.into_iter().cloned().collect(),
        deleted: deleted.into_iter().cloned().collect(),
        modules_affected,
        symbols_affected,
        tests_related,
        digests_missing,
    })
}

/// `codebro facts diff` entry point: compute and print the report.
pub fn facts_diff(root: &Path) -> Result<()> {
    let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let report = compute_facts_diff(&root)?;
    eprintln!("facts diff — {}", root.display());
    if report.digests_missing {
        eprintln!(
            "  note: stored facts carry no per-file digests; run `codebro init` to enable precise diffs"
        );
    }
    print!("{report}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn init_empty_dir_produces_valid_model() {
        let dir = tempfile::tempdir().unwrap();
        run(dir.path()).unwrap();
        let facts = dir.path().join(".codebro/facts.json");
        assert!(facts.exists());
        let model: FactsModel =
            serde_json::from_str(&std::fs::read_to_string(facts).unwrap()).unwrap();
        // Fallback package + build target, no modules/symbols.
        assert_eq!(model.workspaces().len(), 1);
        assert_eq!(model.packages().len(), 1);
        assert_eq!(model.symbols().len(), 0);
    }

    #[test]
    fn init_scans_rust_files_into_symbols() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"probe\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("src/main.rs"),
            "pub struct Config { pub name: String }\npub fn main() {}\n#[test]\nfn test_x() {}\n",
        )
        .unwrap();
        let r = run(dir.path());
        assert!(r.is_ok(), "run failed: {r:?}");
        let facts = dir.path().join(".codebro/facts.json");
        assert!(facts.exists(), "facts.json missing: {:?}", dir.path());
        let model: FactsModel =
            serde_json::from_str(&std::fs::read_to_string(facts).unwrap()).unwrap();
        assert!(
            model.symbols().len() >= 2,
            "expected symbols, got {}",
            model.symbols().len()
        );
        let names: Vec<&str> = model.symbols().iter().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"Config"));
        assert!(names.contains(&"main"));
        // Test detection heuristic picks test_x.
        assert!(!model.tests().is_empty());
    }

    /// Regression (#7): two distinct functions on the same source line must
    /// not collapse into one opaque symbol id. Anonymous arrow functions are
    /// all named `unknown`, so the id must be disambiguated by column, not
    /// only by kind and line.
    #[test]
    fn init_disambiguates_same_line_function_symbols() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("web")).unwrap();
        std::fs::write(
            dir.path().join("package.json"),
            "{\"name\":\"probe-js\",\"version\":\"0.1.0\"}\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("web/app.js"),
            "const first = () => 1; const second = (path, type) => path + type;\n",
        )
        .unwrap();

        run(dir.path()).unwrap();
        let facts = dir.path().join(".codebro/facts.json");
        let model: FactsModel =
            serde_json::from_str(&std::fs::read_to_string(facts).unwrap()).unwrap();

        let same_line: Vec<&crate::engineering_facts::SymbolFact> = model
            .symbols()
            .iter()
            .filter(|s| {
                s.location.line == Some(1) && s.location.file.as_deref() == Some("web/app.js")
            })
            .collect();
        assert!(
            same_line.len() >= 2,
            "expected both same-line functions as symbols, got {}",
            same_line.len()
        );

        let mut ids: Vec<&str> = same_line.iter().map(|s| s.id.as_str()).collect();
        ids.sort_unstable();
        let total = ids.len();
        ids.dedup();
        assert_eq!(
            ids.len(),
            total,
            "same-line symbols collapsed to duplicate ids: {:?}",
            ids
        );
    }

    /// Regression (#8): package and build-target ids must be scoped by
    /// workspace-relative path so same-named packages in different
    /// subprojects (e.g. two Go services sharing a module name) don't
    /// collide into one fact.
    #[test]
    fn init_scopes_package_and_build_target_ids_by_workspace_path() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("services/alpha")).unwrap();
        std::fs::create_dir_all(dir.path().join("services/beta")).unwrap();
        std::fs::write(
            dir.path().join("services/alpha/go.mod"),
            "module example.com/shared\n\ngo 1.21\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("services/beta/go.mod"),
            "module example.com/shared\n\ngo 1.21\n",
        )
        .unwrap();

        run(dir.path()).unwrap();
        let facts = dir.path().join(".codebro/facts.json");
        let model: FactsModel =
            serde_json::from_str(&std::fs::read_to_string(facts).unwrap()).unwrap();

        let packages: Vec<&crate::engineering_facts::PackageFact> =
            model.packages().iter().collect();
        let pkg_ids: Vec<&str> = packages.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(
            pkg_ids.len(),
            2,
            "expected two packages, got ids {pkg_ids:?}"
        );
        let mut sorted = pkg_ids.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(
            sorted.len(),
            pkg_ids.len(),
            "same-named packages in different subprojects collided: {pkg_ids:?}"
        );

        let targets: Vec<&crate::engineering_facts::BuildTargetFact> =
            model.build_targets().iter().collect();
        let target_ids: Vec<&str> = targets.iter().map(|t| t.id.as_str()).collect();
        let mut sorted_t = target_ids.clone();
        sorted_t.sort_unstable();
        sorted_t.dedup();
        assert_eq!(
            sorted_t.len(),
            target_ids.len(),
            "same-named build targets in different subprojects collided: {target_ids:?}"
        );
    }

    /// Regression: frozen evaluation artifacts stay preserved on disk but
    /// their generated source snapshots never enter the engineering fact graph.
    #[test]
    fn init_excludes_eval_results_from_engineering_facts() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"probe\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("src/main.rs"),
            "pub struct LiveConfig { pub name: String }\n",
        )
        .unwrap();

        let trial = dir.path().join("eval/results/dogfood/D1-OFF-1/work");
        std::fs::create_dir_all(trial.join("src")).unwrap();
        std::fs::write(
            trial.join("Cargo.toml"),
            "[package]\nname = \"trial-copy\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        std::fs::write(
            trial.join("src/main.rs"),
            "pub struct TrialOnly { pub value: u8 }\n",
        )
        .unwrap();

        run(dir.path()).unwrap();
        let facts = std::fs::read_to_string(dir.path().join(".codebro/facts.json")).unwrap();
        let model: FactsModel = serde_json::from_str(&facts).unwrap();

        let symbol_names: Vec<&str> = model.symbols().iter().map(|s| s.name.as_str()).collect();
        assert!(symbol_names.contains(&"LiveConfig"));
        assert!(
            !symbol_names.contains(&"TrialOnly"),
            "generated evaluation snapshots must not enter facts"
        );
        assert!(
            !model
                .packages()
                .iter()
                .any(|package| package.name == "trial-copy"),
            "generated evaluation manifests must not enter packages"
        );
        assert!(dir
            .path()
            .join("eval/results/dogfood/D1-OFF-1/work/src/main.rs")
            .exists());
    }

    #[test]
    fn init_is_deterministic() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(
            dir.path().join("src/main.rs"),
            "pub fn a() {}\npub fn b() {}\n",
        )
        .unwrap();
        run(dir.path()).unwrap();
        let first = std::fs::read(dir.path().join(".codebro/facts.json")).unwrap();
        run(dir.path()).unwrap();
        let second = std::fs::read(dir.path().join(".codebro/facts.json")).unwrap();
        assert_eq!(first, second, "re-init must be byte-identical");
    }

    /// Regression: fact correctness pipeline — parser visibility vocabulary
    /// reaches facts intact, `#[test]` markers drive test discovery, calls
    /// made by a test populate `TestFact.tested`, and same-kind same-name
    /// symbols across call-connected modules yield heuristic references.
    #[test]
    fn fact_correctness_visibility_tested_and_references() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"probe\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("src/lib.rs"),
            "pub struct Config {\n    pub id: u32,\n}\npub(crate) fn internal() {}\npub fn run() -> i32 {\n    setup()\n}\n#[test]\nfn verify_run() {\n    let _ = run();\n}\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("src/helper.rs"),
            "pub struct Config {\n    pub id: u32,\n}\npub fn setup() -> i32 {\n    42\n}\n",
        )
        .unwrap();

        run(dir.path()).unwrap();
        let model: FactsModel = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join(".codebro/facts.json")).unwrap(),
        )
        .unwrap();

        let visibility_of = |name: &str| {
            model
                .symbols()
                .iter()
                .filter(|s| s.name == name)
                .map(|s| s.visibility)
                .collect::<Vec<_>>()
        };
        assert_eq!(visibility_of("run"), vec![Visibility::Public]);
        assert_eq!(visibility_of("internal"), vec![Visibility::Internal]);
        assert!(
            visibility_of("Config")
                .iter()
                .all(|v| *v == Visibility::Public),
            "both Config structs must be Public"
        );

        let t = model
            .tests()
            .iter()
            .find(|t| t.name == "verify_run")
            .expect("marker-based test discovery must register #[test]");
        let tested_names: Vec<&str> = t
            .tested
            .iter()
            .map(|id| {
                model
                    .symbols()
                    .iter()
                    .find(|s| s.id.as_str() == id.as_str())
                    .map(|s| s.name.as_str())
                    .unwrap_or("?")
            })
            .collect();
        assert!(
            tested_names.contains(&"run"),
            "verify_run must exercise run(), got {tested_names:?}"
        );

        assert!(
            !model.references().is_empty(),
            "expected heuristic references between same-named symbols in call-connected modules"
        );
    }

    /// Regression: Python flows through the full intelligence pipeline —
    /// structured imports, cross-module verified call edges, and test
    /// linkage via `TestFact.tested`.
    #[test]
    fn python_call_graph_flows_through_the_pipeline() {
        use crate::engineering_facts::{FactId, RelationshipKind};

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("pyproject.toml"),
            "[project]\nname = \"probe\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("helpers.py"),
            "def setup() -> int:\n    return 1\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("main.py"),
            "import helpers\n\n\ndef run() -> int:\n    return setup()\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("test_main.py"),
            "from main import run\n\n\ndef test_run():\n    assert run() == 1\n",
        )
        .unwrap();

        run(dir.path()).unwrap();
        let model: FactsModel = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join(".codebro/facts.json")).unwrap(),
        )
        .unwrap();

        let sym = |name: &str| {
            model
                .symbols()
                .iter()
                .find(|s| s.name == name)
                .unwrap_or_else(|| panic!("missing symbol {name}"))
                .id
                .clone()
        };
        let run_id = sym("run");
        let setup_id = sym("setup");

        // Verified cross-module call edge: main.run → helpers.setup.
        let edge = model
            .relationships()
            .iter()
            .find(|r| {
                r.kind == RelationshipKind::Calls
                    && r.source == FactId::Symbol(run_id.clone())
                    && r.target == FactId::Symbol(setup_id.clone())
            })
            .expect("cross-module python call edge must exist");
        assert!(
            edge.metadata.get("provenance") == Some("verified"),
            "python call edges are AST-derived: {:?}",
            edge.metadata
        );

        // Test linkage: test_run exercises run via a resolved call.
        let t = model
            .tests()
            .iter()
            .find(|t| t.name == "test_run")
            .expect("python test discovered");
        assert!(
            t.tested.iter().any(|id| id.as_str() == run_id.as_str()),
            "test_run must exercise run(), got {:?}",
            t.tested
        );

        // Structured import: main.py's `import helpers` yields an edge.
        assert!(model.relationships().iter().any(|r| {
            r.kind == RelationshipKind::Imports && r.metadata.get("provenance") == Some("verified")
        }));
    }

    #[test]
    fn generation_repo_state_captured_before_fact_generation() {
        // Regression test: generation_repo_state must represent the repo
        // state at the time facts are generated, not after serialization.
        // The invariant is: capture R0 -> generate facts from R0 -> store R0 -> serialize.
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"timing-test\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("src/main.rs"),
            "pub fn hello() -> i32 { 42 }\n",
        )
        .unwrap();

        // Initialize a git repo so RepoState::capture succeeds.
        // Mirror the repo convention: .codebro runtime state is ignored.
        std::fs::write(dir.path().join(".gitignore"), ".codebro/\n").unwrap();
        std::process::Command::new("git")
            .current_dir(dir.path())
            .args(["init"])
            .output()
            .expect("git init succeeded");
        std::process::Command::new("git")
            .current_dir(dir.path())
            .args(["config", "user.email", "test@test.com"])
            .output()
            .expect("git config succeeded");
        std::process::Command::new("git")
            .current_dir(dir.path())
            .args(["config", "user.name", "Test"])
            .output()
            .expect("git config succeeded");
        std::process::Command::new("git")
            .current_dir(dir.path())
            .args(["add", "."])
            .output()
            .expect("git add succeeded");
        std::process::Command::new("git")
            .current_dir(dir.path())
            .args([
                "-c",
                "user.email=codebro@test",
                "-c",
                "user.name=codebro",
                "commit",
                "-m",
                "initial",
            ])
            .output()
            .expect("git commit succeeded");

        // Capture the repo state BEFORE running init.
        let pre_capture = codebro_core::RepoState::capture(&dir.path().to_path_buf());
        assert!(pre_capture.is_some(), "capture must succeed in a git repo");
        let pre_state = pre_capture.unwrap();

        run(dir.path()).unwrap();

        // Load the model from the serialized facts.json.
        let facts = dir.path().join(".codebro/facts.json");
        let model: FactsModel =
            serde_json::from_str(&std::fs::read_to_string(facts).unwrap()).unwrap();

        // The generation_repo_state must be Some and match the pre-generation capture.
        let gen_state = model
            .generation_repo_state()
            .expect("generation_repo_state must be set");
        assert_eq!(
            gen_state.working_tree_hash, pre_state.working_tree_hash,
            "generation_repo_state must reflect pre-generation repo state"
        );
        assert_eq!(
            gen_state.commit_sha, pre_state.commit_sha,
            "generation_repo_state must reflect pre-generation commit SHA"
        );
    }

    /// Regression: call edges must resolve their caller to a real symbol
    /// fact. The parser only knows the bare file name while symbol facts
    /// carry the workspace-relative path; when init failed to normalize
    /// this, every verified edge fell back to a synthetic `anon_call` id
    /// that resolved to no fact, and store validation reported one
    /// `broken_index` issue per relationship.
    #[test]
    fn call_edges_resolve_to_real_symbols_and_store_validates() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"edge-probe\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("src/main.rs"),
            "mod util;\nfn aaa() {}\npub fn main() { aaa(); util::helper(); }\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("src/util.rs"),
            "pub fn helper() -> i32 { 42 }\n",
        )
        .unwrap();

        run(dir.path()).unwrap();
        let model: FactsModel = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join(".codebro/facts.json")).unwrap(),
        )
        .unwrap();

        // Every Calls edge must have both endpoints resolving to real
        // symbol facts — no dangling synthetic ids.
        let sym_ids: std::collections::HashSet<&str> =
            model.symbols().iter().map(|s| s.id.as_str()).collect();
        let mod_ids: std::collections::HashSet<&str> =
            model.modules().iter().map(|m| m.id.as_str()).collect();
        assert!(
            !model.relationships().is_empty(),
            "expected AST-derived relationships"
        );
        let pkg_ids: std::collections::HashSet<String> = model
            .packages()
            .iter()
            .map(|p| p.id.as_str().to_string())
            .collect();
        for r in model.relationships() {
            let endpoint_ok = |e: &crate::engineering_facts::FactId| match e {
                crate::engineering_facts::FactId::Symbol(s) => sym_ids.contains(s.as_str()),
                crate::engineering_facts::FactId::Module(m) => mod_ids.contains(m.as_str()),
                crate::engineering_facts::FactId::Package(p) => pkg_ids.contains(p.as_str()),
                _ => false,
            };
            let src = format!("{:?}", r.source);
            let tgt = format!("{:?}", r.target);
            assert!(
                !src.contains("anon_call") && !tgt.contains("anon_call"),
                "dangling anon_call endpoint in edge {}: {} -> {}",
                r.id,
                src,
                tgt
            );
            assert!(endpoint_ok(&r.source), "unresolved source in {}", r.id);
            assert!(endpoint_ok(&r.target), "unresolved target in {}", r.id);
        }

        // The caller of both calls must be attributed to their enclosing
        // function (`main`), matched by name + workspace-relative path.
        let main_id = model
            .symbols()
            .iter()
            .find(|s| s.name == "main")
            .map(|s| s.id.as_str().to_string())
            .expect("main symbol fact");
        let call_targets_from_main: Vec<String> = model
            .relationships()
            .iter()
            .filter(|r| {
                r.kind == crate::engineering_facts::RelationshipKind::Calls
                    && matches!(&r.source, crate::engineering_facts::FactId::Symbol(s) if s.as_str() == main_id)
            })
            .map(|r| format!("{:?}", r.target))
            .collect();
        assert!(
            call_targets_from_main.iter().any(|t| t.contains("aaa")),
            "main -> aaa edge missing, got {call_targets_from_main:?}"
        );
        assert!(
            call_targets_from_main.iter().any(|t| t.contains("helper")),
            "main -> helper (qualified call) edge missing, got {call_targets_from_main:?}"
        );

        // The frozen store must validate with zero issues.
        let report = crate::fact_store::store::FactStore::build(model.clone()).validate();
        assert!(
            report.passed(),
            "store validation failed: {:?}",
            report.issues.iter().take(5).collect::<Vec<_>>()
        );
        assert_eq!(report.issue_count(), 0);
    }

    /// Regression: import edges must resolve now that import locations use
    /// the workspace-relative path (`find_module_for_file` compares against
    /// module paths keyed by that same relative path).
    #[test]
    fn ast_import_edges_resolve_between_modules() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"import-probe\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("src/main.rs"),
            "mod util;\nuse crate::util;\nfn main() { util::helper(); }\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("src/util.rs"), "pub fn helper() {}\n").unwrap();

        run(dir.path()).unwrap();
        let model: FactsModel = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join(".codebro/facts.json")).unwrap(),
        )
        .unwrap();

        let imports: Vec<_> = model
            .relationships()
            .iter()
            .filter(|r| r.kind == crate::engineering_facts::RelationshipKind::Imports)
            .collect();
        assert!(!imports.is_empty(), "expected AST-derived Imports edges");
        let mod_ids: std::collections::HashSet<&str> =
            model.modules().iter().map(|m| m.id.as_str()).collect();
        for r in &imports {
            let ok = |e: &crate::engineering_facts::FactId| match e {
                crate::engineering_facts::FactId::Module(m) => mod_ids.contains(m.as_str()),
                _ => false,
            };
            assert!(
                ok(&r.source) && ok(&r.target),
                "unresolved import edge {}",
                r.id
            );
        }
    }

    /// init must populate the project identity from the deterministic
    /// workspace surface: description, toolchain, frameworks, architecture
    /// summary and important files.
    #[test]
    fn init_populates_project_identity_from_workspace_surface() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"goal-probe\"\ndescription = \"Probe whether init fills identity.\"\n\n[dependencies]\ntokio = \"1\"\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("src/main.rs"), "pub fn main() {}\n").unwrap();

        run(dir.path()).unwrap();
        let raw =
            std::fs::read_to_string(dir.path().join(".codebro/project_identity.json")).unwrap();
        let identity: serde_json::Value = serde_json::from_str(&raw).unwrap();

        assert_eq!(
            identity["description"], "Probe whether init fills identity.",
            "manifest description flows into identity"
        );
        assert_eq!(identity["build_system"], "cargo");
        assert_eq!(identity["testing_framework"], "cargo test");
        assert!(identity["frameworks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f == "tokio"));
        assert!(!identity["architecture_summary"]
            .as_str()
            .unwrap_or_default()
            .is_empty());
        assert!(!identity["known_modules"].as_array().unwrap().is_empty());
        assert!(identity["important_files"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f == "Cargo.toml"));
    }

    /// Re-running init must never overwrite authored identity data
    /// (goals, constraints, decisions) — inference only fills gaps.
    #[test]
    fn init_preserves_authored_identity_on_reinit() {
        use crate::project_identity::{IdentityChanges, ProjectIdentityUpdater};

        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"merge-probe\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("src/main.rs"), "pub fn main() {}\n").unwrap();

        // First init: inference fills the gaps.
        run(dir.path()).unwrap();

        // Author goals on top of the inferred identity.
        let mut runtime = crate::project_identity::ProjectIdentityRuntime::new(dir.path());
        runtime.load().unwrap();
        let current = runtime.snapshot();
        let mut changes = IdentityChanges::new();
        changes.set_description = Some("Human-authored purpose statement".to_string());
        changes.add_constraints = vec!["never touch release tags".to_string()];
        let mut updater = ProjectIdentityUpdater::new(dir.path());
        let result = updater.update(&current, changes).expect("update applies");
        assert!(result.applied);

        // Re-init: authored values survive; nothing is clobbered.
        run(dir.path()).unwrap();
        let raw =
            std::fs::read_to_string(dir.path().join(".codebro/project_identity.json")).unwrap();
        let identity: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(
            identity["description"], "Human-authored purpose statement",
            "authored description must win over re-inference"
        );
        assert_eq!(identity["build_system"], "cargo", "inferred fields persist");
        assert!(identity["known_constraints"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c == "never touch release tags"));
    }

    /// Documentation mining: ADRs become engineering decisions, an
    /// AGENTS.md Conventions section becomes coding conventions, and
    /// CHANGELOG releases become milestones. Re-running init must be
    /// idempotent — no duplicated mined entries.
    #[test]
    fn init_mines_documented_intent_and_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::create_dir_all(dir.path().join("docs/ADR")).unwrap();
        std::fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"mine-probe\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("src/main.rs"), "pub fn main() {}\n").unwrap();
        std::fs::write(
            dir.path().join("docs/ADR/ADR-001-pick-sqlite.md"),
            "# ADR-001: Pick SQLite\n\n**Status:** Accepted\n\n## Context\nSingle-file embedded storage is enough for v1.\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("AGENTS.md"),
            "## Dev workflow\n\n### Conventions\n\n- Format before commit.\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("CHANGELOG.md"),
            "## [0.1.0] - 2026-01-01\n- first\n",
        )
        .unwrap();

        run(dir.path()).unwrap();
        let read_identity = || {
            let raw =
                std::fs::read_to_string(dir.path().join(".codebro/project_identity.json")).unwrap();
            let identity: serde_json::Value = serde_json::from_str(&raw).unwrap();
            identity
        };
        let identity = read_identity();
        assert_eq!(
            identity["engineering_decisions"][0]["id"], "adr-001-pick-sqlite",
            "ADR decision mined"
        );
        assert_eq!(identity["engineering_decisions"][0]["status"], "Accepted");
        assert!(identity["coding_conventions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c == "Format before commit."));
        assert_eq!(identity["recent_milestones"].as_array().unwrap().len(), 1);

        // Idempotent: second init must not duplicate anything.
        run(dir.path()).unwrap();
        let identity = read_identity();
        assert_eq!(
            identity["engineering_decisions"].as_array().unwrap().len(),
            1
        );
        assert_eq!(
            identity["coding_conventions"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|c| *c == "Format before commit.")
                .count(),
            1
        );
        assert_eq!(identity["recent_milestones"].as_array().unwrap().len(), 1);
    }

    /// Regression: machine-generated source files that embed datasets
    /// (hundreds of MB of array literals with a .py/.js extension) must be
    /// skipped, not read and parsed — parsing them exploded memory (~700 MB
    /// RSS for a single 9 MB file) and CPU until the process appeared to
    /// hang on dataset-heavy repos.
    #[test]
    fn init_skips_oversized_generated_source_files() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"bigdata-probe\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        // Small, legitimate source: parsed normally.
        std::fs::write(
            dir.path().join("src/lib.rs"),
            "pub fn real_fn() -> u32 { 1 }\n",
        )
        .unwrap();
        // Oversized generated "source": 600 KiB of embedded data.
        let big = format!("pub const BLOB: &[u8] = &[\n{}\n];\n", "1,".repeat(300_000));
        std::fs::write(dir.path().join("src/embedded_data.rs"), big).unwrap();

        run(dir.path()).unwrap();
        let model: FactsModel = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join(".codebro/facts.json")).unwrap(),
        )
        .unwrap();

        let names: Vec<&str> = model.symbols().iter().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"real_fn"), "small file must still parse");
        assert!(
            !model
                .modules()
                .iter()
                .any(|m| m.path.as_deref() == Some("src/embedded_data.rs")),
            "oversized file must not produce a module fact"
        );
    }

    /// Receiver-type resolution: `A::new()` and `B::new()` must resolve to
    /// their own impl's method even though the bare name is ambiguous, and
    /// `self.ping_hit()` inside `impl Ping` must pick Ping's method.
    #[test]
    fn receiver_type_disambiguates_same_name_methods() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"recv-probe\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("src/lib.rs"),
            "pub struct Ping;\npub struct Pong;\nimpl Ping { pub fn new() -> Self { Ping } pub fn ping_hit(&self) {} }\nimpl Pong { pub fn new() -> Self { Pong } pub fn pong_hit(&self) {} }\npub fn mainish() { let _p = Ping::new(); let _q = Pong::new(); }\nimpl Ping { pub fn go(&self) { self.ping_hit(); } }\n",
        )
        .unwrap();

        run(dir.path()).unwrap();
        let model: FactsModel = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join(".codebro/facts.json")).unwrap(),
        )
        .unwrap();

        let name_of_id: std::collections::HashMap<&str, &str> = model
            .symbols()
            .iter()
            .map(|s| (s.id.as_str(), s.name.as_str()))
            .collect();
        let endpoint_name = |e: &crate::engineering_facts::FactId| match e {
            crate::engineering_facts::FactId::Symbol(s) => name_of_id.get(s.as_str()).copied(),
            _ => None,
        };

        let calls: Vec<(String, String)> = model
            .relationships()
            .iter()
            .filter(|r| r.kind == crate::engineering_facts::RelationshipKind::Calls)
            .filter_map(|r| {
                Some((
                    endpoint_name(&r.source)?.to_string(),
                    endpoint_name(&r.target)?.to_string(),
                ))
            })
            .collect();

        // Both same-name `new` methods resolved, each exactly once.
        let news: Vec<&String> = calls
            .iter()
            .filter(|(s, t)| s == "mainish" && t == "new")
            .map(|(_, t)| t)
            .collect();
        assert_eq!(
            news.len(),
            2,
            "mainish must reach both new() impls, got {calls:?}"
        );

        // Same-line calls to same-named methods must not produce
        // duplicate relationship ids (id carries a target hash).
        {
            let raw = std::fs::read_to_string(dir.path().join(".codebro/facts.json")).unwrap();
            let model: serde_json::Value = serde_json::from_str(&raw).unwrap();
            let ids: Vec<&str> = model["relationships"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|r| r["id"].as_str())
                .collect();
            let mut sorted = ids.clone();
            sorted.sort_unstable();
            let dupes = sorted.windows(2).filter(|w| w[0] == w[1]).count();
            assert_eq!(dupes, 0, "duplicate relationship ids: {ids:?}");
        }

        // Self-call inside impl Ping resolves to Ping's method only.
        assert!(
            calls.iter().any(|(s, t)| s == "go" && t == "ping_hit"),
            "self.ping_hit() must resolve within impl Ping, got {calls:?}"
        );
        assert!(
            !calls.iter().any(|(_, t)| t == "pong_hit"),
            "no edge may invent a call to pong_hit, got {calls:?}"
        );

        // Untyped variable receivers never invent edges: a uniquely named
        // free function must NOT attract `var.unique_fn()` calls.
        std::fs::write(
            dir.path().join("src/extra.rs"),
            "use crate::{Ping};\npub fn unique_helper() {}\npub fn caller() { let x = 1; x.abs(); unique_helper(); let p = Ping::new(); p.ping_hit(); }\n",
        )
        .unwrap();
        run(dir.path()).unwrap();
        let model: FactsModel = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join(".codebro/facts.json")).unwrap(),
        )
        .unwrap();
        let name_of_id: std::collections::HashMap<&str, &str> = model
            .symbols()
            .iter()
            .map(|s| (s.id.as_str(), s.name.as_str()))
            .collect();
        let endpoint_name = |e: &crate::engineering_facts::FactId| match e {
            crate::engineering_facts::FactId::Symbol(s) => name_of_id.get(s.as_str()).copied(),
            _ => None,
        };
        let extra_calls: Vec<(String, String)> = model
            .relationships()
            .iter()
            .filter(|r| r.kind == crate::engineering_facts::RelationshipKind::Calls)
            .filter_map(|r| {
                Some((
                    endpoint_name(&r.source)?.to_string(),
                    endpoint_name(&r.target)?.to_string(),
                ))
            })
            .collect();
        // Bare unqualified call still resolves.
        assert!(
            extra_calls
                .iter()
                .any(|(s, t)| s == "caller" && t == "unique_helper"),
            "unqualified unique fn must resolve, got {extra_calls:?}"
        );
        // Untyped variable receivers stay honestly unresolved — no edge is
        // invented from bare-name coincidence (`x.abs()`: x bound to a
        // literal, so no type). Let-bound receivers DO resolve via type
        // inference: `p = Ping::new()` types p, disambiguating ping_hit
        // (which exists on both Ping and Pong) to Ping's method.
        let allowed: std::collections::HashSet<&str> =
            ["unique_helper", "new", "ping_hit"].into_iter().collect();
        let invented: Vec<&(String, String)> = extra_calls
            .iter()
            .filter(|(s, t)| s == "caller" && !allowed.contains(t.as_str()))
            .collect();
        assert!(
            invented.is_empty(),
            "untyped receivers must not invent edges, got {invented:?} in {extra_calls:?}"
        );
        // The inferred-type edge must target Ping::ping_hit specifically.
        let ping_hit_target = model
            .symbols()
            .iter()
            .find(|s| s.name == "ping_hit" && s.location.file.as_deref() == Some("src/lib.rs"))
            .map(|s| s.id.clone())
            .expect("ping_hit symbol");
        assert!(
            model.relationships().iter().any(|r| {
                r.kind == crate::engineering_facts::RelationshipKind::Calls
                    && endpoint_name(&r.source) == Some("caller")
                    && r.target == crate::engineering_facts::FactId::Symbol(ping_hit_target.clone())
            }),
            "let-bound receiver must resolve to Ping::ping_hit"
        );
    }

    // ── Phase 4: incremental fact index + facts diff ───────────────────

    #[test]
    fn parse_cache_reuses_unchanged_content() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"cache-probe\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("src/lib.rs"), "pub fn warm() {}\n").unwrap();

        run(dir.path()).unwrap();
        let cache_dir = dir.path().join(".codebro/cache/parse");
        let entries_before: Vec<_> = std::fs::read_dir(&cache_dir).unwrap().flatten().collect();
        assert!(!entries_before.is_empty(), "cache entries must be written");

        run(dir.path()).unwrap();
        let entries_after: Vec<_> = std::fs::read_dir(&cache_dir).unwrap().flatten().collect();
        assert_eq!(
            entries_before.len(),
            entries_after.len(),
            "second run must reuse the cache, not grow it"
        );
    }

    #[test]
    fn facts_json_carries_file_digests_and_stays_backwards_compatible() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/lib.rs"), "pub fn d() {}\n").unwrap();
        run(dir.path()).unwrap();
        let raw = std::fs::read_to_string(dir.path().join(".codebro/facts.json")).unwrap();
        let model: FactsModel = serde_json::from_str(&raw).unwrap();
        assert_eq!(
            model.schema_version(),
            crate::engineering_facts::FACTS_SCHEMA_VERSION
        );
        let digests = model.file_digests().expect("digests present");
        assert!(digests.contains_key("src/lib.rs"));

        // A pre-envelope store without schema_version/file_digests must still load.
        let value: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let mut legacy = value.clone();
        legacy.as_object_mut().unwrap().remove("schema_version");
        legacy["file_digests"] = serde_json::Value::Null;
        let stripped = serde_json::to_string(&legacy).unwrap();
        let old_model: FactsModel = serde_json::from_str(&stripped).unwrap();
        assert_eq!(old_model.schema_version(), "0.0.0");
        assert!(old_model.file_digests().is_none());
    }

    #[test]
    fn compute_facts_diff_reports_modification_and_impact() {
        use crate::init::FactsDiffReport;
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"diff-probe\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("src/lib.rs"),
            "pub fn alpha() {}\n#[test]\nfn test_alpha() {}\n",
        )
        .unwrap();
        run(dir.path()).unwrap();

        // Baseline: no changes.
        let base: FactsDiffReport = compute_facts_diff(dir.path()).unwrap();
        assert!(base.added.is_empty() && base.modified.is_empty() && base.deleted.is_empty());

        // Modify lib.rs, add extra.rs.
        std::fs::write(dir.path().join("src/lib.rs"), "pub fn alpha_changed() {}\n").unwrap();
        std::fs::write(dir.path().join("src/extra.rs"), "pub fn beta() {}\n").unwrap();
        let report: FactsDiffReport = compute_facts_diff(dir.path()).unwrap();
        assert_eq!(report.modified, vec!["src/lib.rs".to_string()]);
        assert_eq!(report.added, vec!["src/extra.rs".to_string()]);
        assert!(report.deleted.is_empty());
        // extra.rs was never indexed, so only lib.rs's stored module counts.
        assert_eq!(report.modules_affected, 1);
        assert!(report.symbols_affected >= 1);
        assert_eq!(report.tests_related, 1);
    }

    // ── Phase 6: engineering dependency graph edges ────────────────────

    #[test]
    fn route_extraction_across_language_families() {
        use crate::init::graph_edges;
        let rust = graph_edges::extract_routes(
            "rust",
            "#[get(\"/users\")]\nasync fn list() {}\n#[post(\"/users\")]\nasync fn create() {}\n",
        );
        assert_eq!(rust.len(), 2);
        assert_eq!(rust[0].method, "GET");
        assert_eq!(rust[0].path, "/users");

        let ts = graph_edges::extract_routes(
            "typescript",
            "app.get('/orders', handler);\nrouter.delete(\"/orders/:id\", h);\n",
        );
        assert_eq!(ts.len(), 2);
        assert_eq!(
            (ts[0].method.as_str(), ts[0].path.as_str()),
            ("GET", "/orders")
        );
        assert_eq!(ts[1].path, "/orders/:id");

        let py = graph_edges::extract_routes(
            "python",
            "@app.get(\"/items\")\ndef list(): ...\n@router.post(\"/items\")\ndef create(): ...\n",
        );
        assert_eq!(py.len(), 2);

        let go = graph_edges::extract_routes("go", "http.HandleFunc(\"/healthz\", handler)\n");
        assert_eq!(go.len(), 1);
        assert_eq!(go[0].path, "/healthz");

        // Non-route text produces nothing.
        assert!(graph_edges::extract_routes("rust", "let x = 1;\n").is_empty());
    }

    /// Regression: the same route may be declared more than once in one file
    /// (for example a test table re-registering endpoints). Route ids used to
    /// be `sym::<file>::<METHOD path>` with no line, so repeated declarations
    /// collapsed into one id and produced duplicate facts.
    #[test]
    fn init_keeps_repeated_route_declarations_distinct() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("cmd")).unwrap();
        std::fs::write(
            dir.path().join("go.mod"),
            "module example.com/routes\n\ngo 1.21\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("cmd/main.go"),
            "package main\n\nimport \"net/http\"\n\nfunc main() {\n\tmux := http.NewServeMux()\n\tmux.HandleFunc(\"/v1/models\", a)\n\tmux.HandleFunc(\"/v1/models\", b)\n}\n",
        )
        .unwrap();

        run(dir.path()).unwrap();
        let model: FactsModel = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join(".codebro/facts.json")).unwrap(),
        )
        .unwrap();

        let routes: Vec<&crate::engineering_facts::SymbolFact> = model
            .symbols()
            .iter()
            .filter(|s| s.kind == crate::engineering_facts::SymbolKind::Route)
            .filter(|s| s.name.contains("/v1/models"))
            .collect();
        assert_eq!(
            routes.len(),
            2,
            "expected both route declarations as facts: {routes:?}"
        );
        let mut ids: Vec<&str> = routes.iter().map(|s| s.id.as_str()).collect();
        ids.sort_unstable();
        let total = ids.len();
        ids.dedup();
        assert_eq!(
            ids.len(),
            total,
            "repeated route declarations collapsed to duplicate ids: {ids:?}"
        );
    }

    #[test]
    fn init_indexes_route_symbols_and_doc_references() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"routes-probe\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("src/main.rs"),
            "#[get(\"/widgets\")]\npub async fn list_widgets() {}\nfn main() {}\n",
        )
        .unwrap();
        // README references the uniquely-named function and an unknown name.
        std::fs::write(
            dir.path().join("README.md"),
            "# Demo\n\nSee `list_widgets` for details; `not_a_real_symbol` is ignored.\n",
        )
        .unwrap();

        run(dir.path()).unwrap();
        let model: FactsModel = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join(".codebro/facts.json")).unwrap(),
        )
        .unwrap();

        let routes: Vec<&str> = model
            .symbols()
            .iter()
            .filter(|s| s.kind == codebro_fact_store::engineering_facts::SymbolKind::Route)
            .map(|s| s.name.as_str())
            .collect();
        assert!(
            routes.iter().any(|n| n.contains("/widgets")),
            "routes: {routes:?}"
        );

        let docs_edges: Vec<_> = model
            .relationships()
            .iter()
            .filter(|r| {
                r.kind == codebro_fact_store::engineering_facts::RelationshipKind::Documents
            })
            .collect();
        assert_eq!(docs_edges.len(), 1, "docs edges: {docs_edges:?}");

        // The manifest itself became a config module wired to its package.
        let config_modules: Vec<_> = model
            .modules()
            .iter()
            .filter(|m| m.path.as_deref() == Some("Cargo.toml"))
            .collect();
        assert_eq!(config_modules.len(), 1);
        let configures: Vec<_> = model
            .relationships()
            .iter()
            .filter(|r| {
                r.kind == codebro_fact_store::engineering_facts::RelationshipKind::Configures
            })
            .collect();
        assert!(!configures.is_empty());
    }
}

#[cfg(test)]
mod go_tests {
    use super::*;

    #[test]
    fn parse_go_mod_extracts_direct_and_indirect() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("go.mod"),
            "module github.com/example/myapp\n\ngo 1.21\n\nrequire (\n\tgithub.com/fiber v1.0.0\n\tgithub.com/uuid v1.6.0 // indirect\n)\n",
        )
        .unwrap();
        let (pkg, targets) = discover_packages(dir.path(), &WorkspaceId::new("ws::x"));
        assert_eq!(pkg.len(), 1);
        assert_eq!(pkg[0].name, "myapp");
        assert_eq!(pkg[0].language, "go");
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].language.as_deref(), Some("go"));

        let deps = &pkg[0].dependencies;
        assert_eq!(deps.len(), 2);
        assert_eq!(deps[0].name, "github.com/fiber");
        assert_eq!(deps[0].kind, DependencyKind::Direct);
        assert_eq!(deps[1].name, "github.com/uuid");
        assert_eq!(deps[1].kind, DependencyKind::Transitive);
    }

    #[test]
    fn go_mod_roundtrip_produces_valid_store() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("go.mod"),
            "module github.com/example/app\n\ngo 1.21\n\nrequire (\n\tgithub.com/x v1.0.0\n)\n",
        )
        .unwrap();
        std::fs::create_dir_all(dir.path().join("internal/breaker")).unwrap();
        std::fs::write(
            dir.path().join("internal/breaker/breaker.go"),
            "package breaker\ntype Breaker struct{}\nfunc (b *Breaker) Allow() bool { return true }\n",
        )
        .unwrap();
        let r = run(dir.path());
        assert!(r.is_ok(), "run failed: {r:?}");
        let facts = dir.path().join(".codebro/facts.json");
        assert!(facts.exists(), "facts.json missing: {:?}", dir.path());
        let model: FactsModel =
            serde_json::from_str(&std::fs::read_to_string(facts).unwrap()).unwrap();
        assert_eq!(model.dependencies().len(), 1);
        assert_eq!(model.symbols().len(), 2); // Breaker + Allow method
        let names: Vec<&str> = model.symbols().iter().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"Allow"));
    }
}

#[cfg(test)]
mod python_node_tests {
    use super::*;

    #[test]
    fn pyproject_extracts_name_version_and_deps() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("pyproject.toml"),
            "[project]\nname = \"mylib\"\nversion = \"0.2.0\"\ndependencies = [\n  \"requests>=2.31\",\n  \"uvicorn[standard]\",\n]\n\n[project.optional-dependencies]\ndev = [\"pytest>=8\"]\n",
        )
        .unwrap();
        let (pkg, targets) = discover_packages(dir.path(), &WorkspaceId::new("ws::x"));
        assert_eq!(pkg[0].name, "mylib");
        assert_eq!(pkg[0].language, "python");
        assert_eq!(pkg[0].version.as_deref(), Some("0.2.0"));
        let names: Vec<(&str, DependencyKind)> = pkg[0]
            .dependencies
            .iter()
            .map(|d| (d.name.as_str(), d.kind))
            .collect();
        assert!(names.contains(&("requests", DependencyKind::Direct)));
        assert!(names.contains(&("uvicorn", DependencyKind::Direct)));
        assert!(names.contains(&("pytest", DependencyKind::Optional)));
        // Specifiers/extras must not leak into dependency names.
        assert!(!pkg[0].dependencies.iter().any(|d| d.name.contains(">")));
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].language.as_deref(), Some("python"));
    }

    #[test]
    fn requirements_txt_falls_back_to_directory_name() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("svc")).unwrap();
        std::fs::write(
            dir.path().join("svc/requirements.txt"),
            "# comment\nflask==3.0.0\ngunicorn\n-e editable-not-a-dep\n",
        )
        .unwrap();
        let (pkg, _) =
            discover_packages(dir.path().join("svc").as_path(), &WorkspaceId::new("ws::x"));
        assert_eq!(pkg[0].name, "svc");
        assert_eq!(pkg[0].language, "python");
        let names: Vec<&str> = pkg[0]
            .dependencies
            .iter()
            .map(|d| d.name.as_str())
            .collect();
        assert!(names.contains(&"flask"));
        assert!(names.contains(&"gunicorn"));
        assert!(!names.iter().any(|n| n.starts_with('-')));
    }

    #[test]
    fn package_json_separates_direct_and_dev_deps() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("package.json"),
            r#"{"name": "@scope/web", "version": "1.4.2", "dependencies": {"express": "^4.19.0"}, "devDependencies": {"typescript": "~5.4"}}"#,
        )
        .unwrap();
        let (pkg, targets) = discover_packages(dir.path(), &WorkspaceId::new("ws::x"));
        assert_eq!(pkg[0].name, "@scope/web");
        assert_eq!(pkg[0].language, "javascript");
        let kinds: Vec<(&str, DependencyKind)> = pkg[0]
            .dependencies
            .iter()
            .map(|d| (d.name.as_str(), d.kind))
            .collect();
        assert!(kinds.contains(&("express", DependencyKind::Direct)));
        assert!(kinds.contains(&("typescript", DependencyKind::Dev)));
        assert_eq!(targets[0].language.as_deref(), Some("javascript"));

        // tsconfig.json promotes the workspace to typescript.
        std::fs::write(dir.path().join("tsconfig.json"), "{}").unwrap();
        let (pkg2, targets2) = discover_packages(dir.path(), &WorkspaceId::new("ws::x"));
        assert_eq!(pkg2[0].language, "typescript");
        assert_eq!(targets2[0].language.as_deref(), Some("typescript"));
    }

    #[test]
    fn python_workspace_end_to_end_produces_symbols_and_clean_module_names() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("pyproject.toml"),
            "[project]\nname = \"widget\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        std::fs::create_dir_all(dir.path().join("src/widget")).unwrap();
        std::fs::write(
            dir.path().join("src/widget/engine.py"),
            "import os\n\nclass Engine:\n    def start(self):\n        return os.environ.get(\"X\")\n\ndef ignite(engine):\n    return engine.start()\n",
        )
        .unwrap();
        let r = run(dir.path());
        assert!(r.is_ok(), "run failed: {r:?}");
        let facts_path = dir.path().join(".codebro/facts.json");
        let model: FactsModel =
            serde_json::from_str(&std::fs::read_to_string(facts_path).unwrap()).unwrap();

        // Symbols: class + method + function.
        let names: Vec<&str> = model.symbols().iter().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"Engine"), "symbols: {names:?}");
        assert!(names.contains(&"start"), "symbols: {names:?}");
        assert!(names.contains(&"ignite"), "symbols: {names:?}");

        // Module name carries no ".py" extension.
        assert!(
            model
                .modules()
                .iter()
                .any(|m| m.name == "src::widget::engine"),
            "modules: {:?}",
            model.modules().iter().map(|m| &m.name).collect::<Vec<_>>()
        );

        // Dependency fact from pyproject (none declared here) and package language.
        assert_eq!(model.dependencies().len(), 0);
        let pkgs = model.packages();
        assert!(
            pkgs.iter().all(|p| p.language.as_deref() == Some("python")),
            "packages: {:?}",
            pkgs.iter().map(|p| &p.language).collect::<Vec<_>>()
        );
    }

    #[test]
    fn node_workspace_roundtrip_produces_valid_store() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("package.json"),
            r#"{"name": "webapp", "dependencies": {"left-pad": "1.3.0"}}"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("index.ts"),
            "export function boot(): string {\n  return \"ok\";\n}\n",
        )
        .unwrap();
        let r = run(dir.path());
        assert!(r.is_ok(), "run failed: {r:?}");
        let facts_path = dir.path().join(".codebro/facts.json");
        let model: FactsModel =
            serde_json::from_str(&std::fs::read_to_string(facts_path).unwrap()).unwrap();
        assert_eq!(model.dependencies().len(), 1);
        let names: Vec<&str> = model.symbols().iter().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"boot"), "symbols: {names:?}");
    }

    // ── Phase 3: universal repository intelligence ─────────────────────

    #[test]
    fn multi_manifest_workspace_discovers_member_packages() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/*\"]\n",
        )
        .unwrap();
        for (name, dep) in [("core", None), ("server", Some("serde"))] {
            let crate_dir = dir.path().join("crates").join(name);
            std::fs::create_dir_all(crate_dir.join("src")).unwrap();
            let dep_section = match dep {
                Some(d) => format!("\n[dependencies]\n{d} = \"1\"\n"),
                None => String::new(),
            };
            std::fs::write(
                crate_dir.join("Cargo.toml"),
                format!("[package]\nname = \"demo-{name}\"\nversion = \"0.1.0\"\n{dep_section}"),
            )
            .unwrap();
            std::fs::write(crate_dir.join("src/lib.rs"), "pub fn x() {}\n").unwrap();
        }
        run(dir.path()).unwrap();
        let model: FactsModel = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join(".codebro/facts.json")).unwrap(),
        )
        .unwrap();
        let names: Vec<&str> = model.packages().iter().map(|p| p.name.as_str()).collect();
        assert!(names.contains(&"demo-core"), "packages: {names:?}");
        assert!(names.contains(&"demo-server"), "packages: {names:?}");
        assert_eq!(model.dependencies().len(), 1, "deps: {names:?}");
    }

    #[test]
    fn language_facts_aggregate_scanned_files() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(
            dir.path().join("src/lib.rs"),
            "pub fn a() {}\npub fn b() {}\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("helper.py"), "def f():\n    pass\n").unwrap();
        run(dir.path()).unwrap();
        let model: FactsModel = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join(".codebro/facts.json")).unwrap(),
        )
        .unwrap();
        assert!(
            model.languages().len() >= 2,
            "langs: {:?}",
            model.languages()
        );
        let rust = model
            .languages()
            .iter()
            .find(|l| l.name == "rust")
            .expect("rust language fact");
        assert_eq!(rust.file_count, 1);
        assert_eq!(rust.line_count, 2);
        let py = model
            .languages()
            .iter()
            .find(|l| l.name == "python")
            .expect("python language fact");
        assert_eq!(py.file_count, 1);
    }

    #[test]
    fn framework_facts_require_dependency_evidence() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("package.json"),
            r#"{"name": "web", "dependencies": {"express": "^4.18.0", "left-pad": "1.3.0"}}"#,
        )
        .unwrap();
        std::fs::write(dir.path().join("index.js"), "const x = 1;\n").unwrap();
        run(dir.path()).unwrap();
        let model: FactsModel = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join(".codebro/facts.json")).unwrap(),
        )
        .unwrap();
        let frameworks: Vec<(&str, &str)> = model
            .frameworks()
            .iter()
            .map(|f| (f.name.as_str(), f.evidence.as_str()))
            .collect();
        assert!(
            frameworks.contains(&("Express", "express")),
            "frameworks: {frameworks:?}"
        );
        // left-pad proves nothing — no framework fact may exist for it.
        assert!(
            !frameworks.iter().any(|(name, _)| *name == "left-pad"),
            "frameworks: {frameworks:?}"
        );
        assert_eq!(model.frameworks().len(), 1);
    }

    #[test]
    fn entry_point_facts_from_conventions_and_manifests() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"svc\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("src/main.rs"), "fn main() {}\n").unwrap();
        run(dir.path()).unwrap();
        let model: FactsModel = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join(".codebro/facts.json")).unwrap(),
        )
        .unwrap();
        let entries: Vec<&str> = model
            .entry_points()
            .iter()
            .map(|e| e.path.as_str())
            .collect();
        assert!(entries.contains(&"src/main.rs"), "entries: {entries:?}");
        let main = model
            .entry_points()
            .iter()
            .find(|e| e.path == "src/main.rs")
            .unwrap();
        assert_eq!(main.name, "svc");
        assert_eq!(
            main.kind,
            codebro_fact_store::engineering_facts::EntryPointKind::Binary
        );
    }

    #[test]
    fn detect_patterns_flags_cargo_workspace_and_polyglot() {
        use crate::init::repo_intel;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("Cargo.toml"), "[workspace]\nmembers = []\n").unwrap();
        let mut stats: repo_intel::LangStats = Default::default();
        stats.insert("rust".into(), (3, 100));
        stats.insert("python".into(), (1, 20));
        let pkgs = vec![repo_intel::PackageDeps {
            id: PackageId::new("pkg::a"),
            name: "a".into(),
            language: "rust".into(),
            path: dir.path().to_path_buf(),
            dep_names: vec![],
        }];
        let patterns = repo_intel::detect_patterns(dir.path(), &pkgs, &stats);
        assert!(
            patterns.contains(&"multi-language".to_string()),
            "{patterns:?}"
        );
    }

    #[test]
    fn discover_source_files_respects_max_file_cap_deterministically() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        for name in ["b.rs", "a.rs", "c.rs"] {
            std::fs::write(dir.path().join("src").join(name), "pub fn f() {}\n").unwrap();
        }
        let (files, skipped) = super::discover_source_files_with_max(dir.path(), 2);
        let rels: Vec<String> = files
            .iter()
            .map(|p| {
                p.strip_prefix(dir.path())
                    .unwrap()
                    .to_string_lossy()
                    .to_string()
            })
            .collect();
        assert_eq!(rels, vec!["src/a.rs".to_string(), "src/b.rs".to_string()]);
        assert_eq!(skipped, 1);
    }
}
