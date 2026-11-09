//! SCIP is binding evidence, never an unqualified runtime call graph.
use anyhow::{Context, Result, bail};
use protobuf::Message;
use scip::types::{Document, Index, Occurrence, PositionEncoding, occurrence::Typed_range};
use semweft_core::*;
use serde_json::{Value, json};
use std::{collections::BTreeMap, fs, io::Read, path::Path, time::Instant};

pub const ADAPTER_VERSION: &str = "scip-adapter@0.3-go-static-dispatch";
const MAX_SCIP_INDEX_BYTES: u64 = 128 * 1024 * 1024;
const MAX_SCIP_MANIFEST_BYTES: u64 = 16 * 1024 * 1024;

pub fn source_manifest(snapshot: &Snapshot) -> Value {
    let mut manifest = json!({"schema_version":"0.1","workspace_id":snapshot.manifest.workspace_id,
        "analysis_config":snapshot.manifest.analysis_versions.get("analysis_config"),
        "files":snapshot.manifest.files.iter().map(|(p,f)|(p.clone(),f.file_hash.clone())).collect::<BTreeMap<_,_>>(),
        "binary_files":snapshot.manifest.binary_files});
    if let Some(environment) = snapshot
        .manifest
        .analysis_versions
        .get("go_build_environment")
    {
        manifest["go_build_environment"] = json!(environment);
    }
    manifest
}

fn read_bounded(path: &Path, description: &str, limit: u64, deadline: Instant) -> Result<Vec<u8>> {
    check_deadline(deadline)?;
    // Inspect before opening so a FIFO is rejected without waiting for a writer.
    let metadata = fs::metadata(path)
        .with_context(|| format!("invalid_argument: cannot read {description}"))?;
    if !metadata.is_file() {
        bail!("invalid_argument: {description} must be a regular file");
    }
    if metadata.len() > limit {
        bail!("invalid_argument: {description} exceeds the {limit} byte limit");
    }
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // A path swapped for a FIFO after the metadata check cannot block open.
        // O_NONBLOCK has no effect on regular-file reads.
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options
        .open(path)
        .with_context(|| format!("invalid_argument: cannot read {description}"))?;
    let opened = file
        .metadata()
        .with_context(|| format!("invalid_argument: cannot inspect {description}"))?;
    if !opened.is_file() {
        bail!("invalid_argument: {description} must be a regular file");
    }
    if opened.len() > limit {
        bail!("invalid_argument: {description} exceeds the {limit} byte limit");
    }
    let mut bounded = file.take(limit.saturating_add(1));
    let mut bytes = Vec::new();
    let mut chunk = [0; 64 * 1024];
    loop {
        check_deadline(deadline)?;
        let read = bounded
            .read(&mut chunk)
            .with_context(|| format!("invalid_argument: cannot read {description}"))?;
        if read == 0 {
            break;
        }
        bytes.extend_from_slice(&chunk[..read]);
        if bytes.len() as u64 > limit {
            bail!("invalid_argument: {description} exceeds the {limit} byte limit");
        }
    }
    check_deadline(deadline)?;
    Ok(bytes)
}

pub fn load_with_deadline(path: &Path, deadline: Instant) -> Result<(Index, String)> {
    let bytes = read_bounded(path, "SCIP index", MAX_SCIP_INDEX_BYTES, deadline)?;
    let index =
        Index::parse_from_bytes(&bytes).context("invalid_argument: malformed SCIP index")?;
    check_deadline(deadline)?;
    let tool = index
        .metadata
        .as_ref()
        .and_then(|m| m.tool_info.as_ref())
        .context("invalid_argument: SCIP tool name and version are required")?;
    if tool.name.is_empty() || tool.version.is_empty() {
        bail!("invalid_argument: SCIP tool name and version are required");
    }
    let backend = format!("scip:{}@{}:{}", tool.name, tool.version, digest(&bytes));
    Ok((index, backend))
}

pub(crate) fn load_manifest(path: &Path, deadline: Instant) -> Result<Value> {
    let bytes = read_bounded(
        path,
        "SCIP source manifest",
        MAX_SCIP_MANIFEST_BYTES,
        deadline,
    )?;
    let manifest = serde_json::from_slice(&bytes)
        .context("invalid_argument: malformed SCIP source manifest")?;
    check_deadline(deadline)?;
    Ok(manifest)
}

fn key(file: &str, symbol: &str) -> String {
    if symbol.starts_with("local ") {
        format!("{file}\0{symbol}")
    } else {
        symbol.into()
    }
}

fn position_encoding(index: &Index, document: &Document) -> Option<PositionEncoding> {
    if document.position_encoding.value() == 0
        && index
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.tool_info.as_ref())
            .is_some_and(|tool| tool.name == "scip-typescript" && tool.version == "0.6.0")
    {
        Some(PositionEncoding::UTF16CodeUnitOffsetFromLineStart)
    } else {
        document.position_encoding.enum_value().ok()
    }
}

fn span(
    occurrence: &Occurrence,
    source: &LineIndex<'_>,
    encoding: Option<PositionEncoding>,
) -> Result<Span> {
    let range = match &occurrence.typed_range {
        Some(Typed_range::SingleLineRange(r)) => {
            vec![r.line, r.start_character, r.line, r.end_character]
        }
        Some(Typed_range::MultiLineRange(r)) => {
            vec![r.start_line, r.start_character, r.end_line, r.end_character]
        }
        None => match occurrence.range.as_slice() {
            [a, b, c] => vec![*a, *b, *a, *c],
            [a, b, c, d] => vec![*a, *b, *c, *d],
            _ => bail!("invalid SCIP range length"),
        },
        _ => bail!("unsupported SCIP typed range"),
    };
    let point = |line: i32, column: i32| -> Result<Position> {
        let line = u32::try_from(line).context("negative SCIP line")?;
        let column = u32::try_from(column).context("negative SCIP column")?;
        match encoding {
            Some(PositionEncoding::UTF8CodeUnitOffsetFromLineStart) => {
                let pos = Position {
                    line: line.checked_add(1).context("line overflow")?,
                    column: column.checked_add(1).context("column overflow")?,
                };
                source.byte_offset(pos).map_err(anyhow::Error::msg)?;
                Ok(pos)
            }
            Some(PositionEncoding::UTF16CodeUnitOffsetFromLineStart) => {
                source.from_utf16(line, column).map_err(anyhow::Error::msg)
            }
            Some(PositionEncoding::UTF32CodeUnitOffsetFromLineStart) => {
                let text = source
                    .line(line.checked_add(1).context("line overflow")?)
                    .map_err(anyhow::Error::msg)?;
                let byte = text
                    .char_indices()
                    .map(|(i, _)| i)
                    .chain(std::iter::once(text.len()))
                    .nth(column as usize)
                    .context("SCIP column out of bounds")?;
                Ok(Position {
                    line: line + 1,
                    column: u32::try_from(byte)?
                        .checked_add(1)
                        .context("column overflow")?,
                })
            }
            _ => bail!("SCIP position encoding is unspecified or unsupported"),
        }
    };
    let result = Span {
        start: point(range[0], range[1])?,
        end: point(range[2], range[3])?,
    };
    if result.start >= result.end {
        bail!("empty or reversed SCIP range");
    }
    Ok(result)
}

struct SyntaxIndexes<'a> {
    declarations: BTreeMap<&'a str, BTreeMap<Span, Vec<&'a Symbol>>>,
    calls: BTreeMap<&'a str, BTreeMap<Span, &'a CallSite>>,
    occurrences: BTreeMap<&'a str, BTreeMap<Span, &'a semweft_core::Occurrence>>,
    #[cfg(test)]
    lookup_count: std::cell::Cell<usize>,
}

impl<'a> SyntaxIndexes<'a> {
    fn new(snapshot: &'a Snapshot, deadline: Instant) -> Result<Self> {
        let mut declarations = BTreeMap::<&str, BTreeMap<Span, Vec<&Symbol>>>::new();
        for symbol in &snapshot.syntax.symbols {
            check_deadline(deadline)?;
            declarations
                .entry(symbol.file.as_str())
                .or_default()
                .entry(symbol.name_span)
                .or_default()
                .push(symbol);
        }
        let mut calls = BTreeMap::<&str, BTreeMap<Span, &CallSite>>::new();
        for call in &snapshot.syntax.calls {
            check_deadline(deadline)?;
            // `find` previously selected the first call at a coordinate.
            calls
                .entry(call.file.as_str())
                .or_default()
                .entry(call.span)
                .or_insert(call);
        }
        let mut occurrences = BTreeMap::<&str, BTreeMap<Span, &semweft_core::Occurrence>>::new();
        for occurrence in &snapshot.syntax.occurrences {
            check_deadline(deadline)?;
            // Preserve the same first-entry behavior for duplicate occurrences.
            occurrences
                .entry(occurrence.file.as_str())
                .or_default()
                .entry(occurrence.span)
                .or_insert(occurrence);
        }
        Ok(Self {
            declarations,
            calls,
            occurrences,
            #[cfg(test)]
            lookup_count: std::cell::Cell::new(0),
        })
    }

    #[inline]
    fn record_lookup(&self) {
        #[cfg(test)]
        self.lookup_count.set(self.lookup_count.get() + 1);
    }

    fn declarations(&self, file: &str, span: Span) -> Option<&[&'a Symbol]> {
        self.record_lookup();
        self.declarations
            .get(file)
            .and_then(|spans| spans.get(&span))
            .map(Vec::as_slice)
    }

    fn call(&self, file: &str, span: Span) -> Option<&'a CallSite> {
        self.record_lookup();
        self.calls
            .get(file)
            .and_then(|spans| spans.get(&span))
            .copied()
    }

    fn occurrence(&self, file: &str, span: Span) -> Option<&'a semweft_core::Occurrence> {
        self.record_lookup();
        self.occurrences
            .get(file)
            .and_then(|spans| spans.get(&span))
            .copied()
    }
}

pub fn analyze(
    index: &Index,
    snapshot: &Snapshot,
    backend: &str,
    deadline: Instant,
) -> Result<(SemanticBatch, Vec<Relation>, Vec<Diagnostic>)> {
    let syntax_indexes = SyntaxIndexes::new(snapshot, deadline)?;
    analyze_indexed(index, snapshot, backend, deadline, &syntax_indexes)
}

fn analyze_indexed(
    index: &Index,
    snapshot: &Snapshot,
    backend: &str,
    deadline: Instant,
    syntax_indexes: &SyntaxIndexes<'_>,
) -> Result<(SemanticBatch, Vec<Relation>, Vec<Diagnostic>)> {
    let mut gaps = vec![];
    if let Some(metadata) = index.metadata.as_ref() {
        let tool = metadata.tool_info.as_ref();
        gaps.push(Diagnostic{code:"scip_build_context".into(),file:None,message:json!({
            "tool":tool.map(|t|&t.name),"version":tool.map(|t|&t.version),
            "arguments":tool.map(|t|&t.arguments),"project_root":metadata.project_root,
            "basis":"producer-declared metadata and verified source manifest; compiler flags and conditional activation are not reconstructed"
        }).to_string()});
    }
    let mut mapped = vec![];
    let mut line_indices = BTreeMap::new();
    for (path, file) in &snapshot.manifest.files {
        check_deadline(deadline)?;
        line_indices.insert(path, LineIndex::new(&file.content));
    }
    let mut definitions = BTreeMap::<String, Vec<&Symbol>>::new();
    for document in &index.documents {
        check_deadline(deadline)?;
        crate::workspace::safe_relative(&document.relative_path)?;
        let Some(file) = snapshot.manifest.files.get(&document.relative_path) else {
            gaps.push(Diagnostic {
                code: "scip_document_outside_scope".into(),
                file: Some(document.relative_path.clone()),
                message: "SCIP document is outside the captured source scope".into(),
            });
            continue;
        };
        if !document.text.is_empty() && document.text != file.content {
            bail!(
                "content_mismatch: SCIP text differs for {}",
                document.relative_path
            );
        }
        let encoding = position_encoding(index, document);
        if document.position_encoding.value() == 0
            && encoding == Some(PositionEncoding::UTF16CodeUnitOffsetFromLineStart)
        {
            gaps.push(Diagnostic {
                code: "scip_position_encoding_compatibility".into(),
                file: Some(document.relative_path.clone()),
                message: "scip-typescript@0.6.0 omits document position_encoding; using its verified TypeScript UTF-16 range convention, not metadata text_document_encoding".into(),
            });
        }
        for occurrence in &document.occurrences {
            check_deadline(deadline)?;
            if occurrence.symbol.is_empty() {
                continue;
            }
            let span = match span(occurrence, &line_indices[&document.relative_path], encoding) {
                Ok(span) => span,
                Err(error) => {
                    gaps.push(Diagnostic {
                        code: "scip_position_mapping_gap".into(),
                        file: Some(document.relative_path.clone()),
                        message: error.to_string(),
                    });
                    continue;
                }
            };
            let identity = key(&document.relative_path, &occurrence.symbol);
            if occurrence.symbol_roles & 1 != 0 {
                let symbols = syntax_indexes
                    .declarations(&document.relative_path, span)
                    .unwrap_or(&[]);
                if symbols.len() == 1 {
                    let candidates = definitions.entry(identity.clone()).or_default();
                    if !candidates.contains(&symbols[0]) {
                        candidates.push(symbols[0]);
                    }
                } else {
                    gaps.push(Diagnostic {
                        code: "scip_definition_mapping_gap".into(),
                        file: Some(document.relative_path.clone()),
                        message: format!(
                            "{} does not align with a unique captured declaration",
                            occurrence.symbol
                        ),
                    });
                }
            }
            mapped.push((document, occurrence, span, identity));
        }
    }
    let mut outcomes = BTreeMap::<String, CallResolution>::new();
    let mut references = BTreeMap::new();
    for (document, occurrence, span, identity) in mapped {
        check_deadline(deadline)?;
        if occurrence.symbol_roles & (1 | 64) != 0 {
            continue;
        }
        let Some(targets) = definitions.get(&identity) else {
            gaps.push(Diagnostic {
                code: "scip_external_or_unresolved_symbol".into(),
                file: Some(document.relative_path.clone()),
                message: format!(
                    "{} at {}:{} has no aligned definition in this source scope",
                    occurrence.symbol, span.start.line, span.start.column
                ),
            });
            continue;
        };
        let call = syntax_indexes.call(&document.relative_path, span);
        if let Some(call) = call {
            let outcome =
                outcomes
                    .entry(call.callsite_id.clone())
                    .or_insert_with(|| CallResolution {
                        callsite_id: call.callsite_id.clone(),
                        targets: vec![],
                        diagnostics: vec![],
                        cfg_inactive: false,
                    });
            if call.kind == CallKind::Indirect {
                continue;
            }
            for target in targets
                .iter()
                .filter(|s| matches!(s.kind.as_str(), "function" | "trait_method"))
            {
                if !outcome
                    .targets
                    .iter()
                    .any(|t| t.symbol_id == target.symbol_id)
                {
                    outcome.targets.push(Target {
                        symbol_id: target.symbol_id.clone(),
                        file: target.file.clone(),
                        span: target.name_span,
                        concrete_function: target.kind == "function",
                        derivation: if call.kind == CallKind::Method
                            && call.file.ends_with(".go")
                            && target.file.ends_with(".go")
                            && target.kind == "function"
                        {
                            TargetDerivation::ScipGoStaticBinding
                        } else {
                            TargetDerivation::ScipBinding
                        },
                    });
                }
            }
            continue;
        }
        let syntax = syntax_indexes.occurrence(&document.relative_path, span);
        let Some(syntax) = syntax else {
            gaps.push(Diagnostic {
                code: "scip_reference_mapping_gap".into(),
                file: Some(document.relative_path.clone()),
                message: format!(
                    "{} occurrence does not align with syntax",
                    occurrence.symbol
                ),
            });
            continue;
        };
        let kind = if occurrence.symbol_roles & 2 != 0 {
            "import"
        } else if occurrence.symbol_roles & 4 != 0 {
            "write"
        } else {
            &syntax.kind
        };
        let caller = syntax
            .enclosing_symbol_id
            .clone()
            .unwrap_or_else(|| format!("file:{}", document.relative_path));
        for target in targets {
            let id = identity_relation(
                kind,
                &caller,
                &target.symbol_id,
                &document.relative_path,
                span,
            );
            let certainty = if targets.len() == 1 {
                Certainty::Definite
            } else {
                Certainty::Candidate
            };
            references.insert(
                id.clone(),
                Relation {
                    relation_id: id.clone(),
                    kind: kind.into(),
                    from_symbol: caller.clone(),
                    to_symbol: target.symbol_id.clone(),
                    file: document.relative_path.clone(),
                    span,
                    certainty: certainty.clone(),
                    freshness: "current".into(),
                    runtime: "unavailable".into(),
                    origin: None,
                    evidence: vec![Evidence {
                        evidence_id: semweft_core::identity("ev", &[&id, backend]),
                        source: "L3".into(),
                        certainty,
                        indexer: backend.into(),
                        derivation: format!(
                            "SCIP occurrence {} aligned to captured syntax",
                            occurrence.symbol
                        )
                        .into(),
                        file_hash: snapshot.manifest.files[&document.relative_path]
                            .file_hash
                            .as_str()
                            .into(),
                    }],
                },
            );
        }
    }
    let mut resolutions = Vec::with_capacity(snapshot.syntax.calls.len());
    for call in &snapshot.syntax.calls {
        check_deadline(deadline)?;
        // Keep one resolution per syntax call. If callsite ids repeat, removal
        // intentionally leaves later duplicates unresolved as before.
        resolutions.push(
            outcomes
                .remove(&call.callsite_id)
                .unwrap_or_else(|| CallResolution {
                    callsite_id: call.callsite_id.clone(),
                    targets: vec![],
                    cfg_inactive: false,
                    diagnostics: vec![Diagnostic {
                        code: "scip_unresolved_call".into(),
                        file: Some(call.file.clone()),
                        message: format!("No aligned SCIP call binding for {}", call.expression),
                    }],
                }),
        );
    }
    gaps.push(Diagnostic{code:"scip_scope".into(),file:None,message:"SCIP bindings aligned with captured syntax; macro expansions, external consumers and exhaustive runtime dispatch are outside this model".into()});
    check_deadline(deadline)?;
    Ok((
        SemanticBatch {
            snapshot_id: snapshot.snapshot_id.clone(),
            syntax_epoch: snapshot.syntax_epoch,
            input_hash: snapshot.input_hash.clone(),
            backend: backend.into(),
            resolutions,
            diagnostics: gaps.clone(),
        },
        references.into_values().collect(),
        vec![],
    ))
}

pub fn identity_relation(kind: &str, from: &str, to: &str, file: &str, span: Span) -> String {
    semweft_core::identity(
        "rel",
        &[kind, from, to, file, &serde_json::to_string(&span).unwrap()],
    )
}

fn check_deadline(deadline: Instant) -> Result<()> {
    crate::query::check_cancelled()?;
    if Instant::now() >= deadline {
        bail!("timeout: SCIP import exceeded query deadline");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use scip::types::{Metadata, ToolInfo};

    fn point(line: u32, column: u32) -> Position {
        Position { line, column }
    }

    fn coordinate(start: (u32, u32), end: (u32, u32)) -> Span {
        Span {
            start: point(start.0, start.1),
            end: point(end.0, end.1),
        }
    }

    fn symbol(id: &str, file: &str, name_span: Span) -> Symbol {
        Symbol {
            symbol_id: id.into(),
            name: id.into(),
            qualified_name: id.into(),
            kind: "function".into(),
            file: file.into(),
            file_hash: "hash".into(),
            span: name_span,
            name_span,
            signature: String::new(),
        }
    }

    fn call(id: &str, file: &str, span: Span) -> CallSite {
        CallSite {
            callsite_id: id.into(),
            caller_id: None,
            file: file.into(),
            file_hash: "hash".into(),
            span,
            expression: "target".into(),
            kind: CallKind::Direct,
        }
    }

    fn syntax_occurrence(name: &str, file: &str, span: Span) -> semweft_core::Occurrence {
        semweft_core::Occurrence {
            name: name.into(),
            file: file.into(),
            span,
            kind: "read".into(),
            enclosing_symbol_id: Some(format!("caller-{name}")),
        }
    }

    fn scip_occurrence(symbol: &str, range: &[i32], roles: i32) -> Occurrence {
        let mut occurrence = Occurrence::new();
        occurrence.symbol = symbol.into();
        occurrence.symbol_roles = roles;
        occurrence.range = range.to_vec();
        occurrence
    }

    #[test]
    fn coordinate_indexes_avoid_syntax_rescans_and_preserve_duplicate_semantics() {
        let definition = coordinate((1, 4), (1, 10));
        let call_span = coordinate((2, 15), (2, 21));
        let reference_span = coordinate((3, 18), (3, 24));
        let unrelated = coordinate((1, 1), (1, 2));
        let source = "fn target() {}\nfn caller() { target(); }\nfn reference() { target; }\n";
        let manifest = Manifest {
            workspace_id: "scip-index-test".into(),
            files: BTreeMap::from([("input.rs".into(), SourceFile::new(source))]),
            binary_files: BTreeMap::new(),
            analysis_versions: BTreeMap::new(),
            scope: "test".into(),
        };
        let mut syntax = SyntaxFacts {
            symbols: vec![symbol("target", "input.rs", definition)],
            calls: vec![
                call("first-call", "input.rs", call_span),
                call("duplicate-call", "input.rs", call_span),
            ],
            occurrences: vec![
                syntax_occurrence("first", "input.rs", reference_span),
                syntax_occurrence("duplicate", "input.rs", reference_span),
            ],
            ..SyntaxFacts::default()
        };
        // Same-coordinate declarations remain a vector: length two must never
        // collapse into an apparently unique definition.
        syntax
            .symbols
            .push(symbol("target", "input.rs", definition));
        syntax.symbols.pop();
        let ambiguous = coordinate((9, 1), (9, 2));
        syntax
            .symbols
            .push(symbol("ambiguous-a", "other.rs", ambiguous));
        syntax
            .symbols
            .push(symbol("ambiguous-b", "other.rs", ambiguous));
        // Enough unrelated syntax to make the old SCIP-by-syntax scans costly;
        // lookup_count below is deterministic and does not rely on timing.
        for item in 0..4096 {
            syntax
                .symbols
                .push(symbol(&format!("unrelated-{item}"), "other.rs", unrelated));
            syntax.calls.push(call(
                &format!("unrelated-call-{item}"),
                "other.rs",
                unrelated,
            ));
            syntax
                .occurrences
                .push(syntax_occurrence("unrelated", "other.rs", unrelated));
        }
        let snapshot = Snapshot {
            snapshot_id: "snapshot".into(),
            syntax_epoch: 1,
            input_hash: manifest.input_hash(),
            manifest,
            syntax,
        };
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        let indexes = SyntaxIndexes::new(&snapshot, deadline).unwrap();
        assert_eq!(
            indexes.declarations("other.rs", ambiguous).unwrap().len(),
            2
        );
        // Reset after the direct ambiguity assertion; analyze_indexed performs
        // one definition, two call-coordinate and one occurrence lookup.
        indexes.lookup_count.set(0);
        let mut document = Document::new();
        document.relative_path = "input.rs".into();
        document.position_encoding = PositionEncoding::UTF8CodeUnitOffsetFromLineStart.into();
        document.occurrences = vec![
            scip_occurrence("target-symbol", &[0, 3, 9], 1),
            scip_occurrence("target-symbol", &[1, 14, 20], 0),
            scip_occurrence("target-symbol", &[2, 17, 23], 0),
        ];
        let mut index = Index::new();
        index.documents = vec![document];
        let (batch, references, _) =
            analyze_indexed(&index, &snapshot, "test", deadline, &indexes).unwrap();
        assert_eq!(indexes.lookup_count.get(), 4);
        assert_eq!(batch.resolutions[0].callsite_id, "first-call");
        assert_eq!(batch.resolutions[0].targets.len(), 1);
        assert_eq!(batch.resolutions[1].callsite_id, "duplicate-call");
        assert_eq!(
            batch.resolutions[1].diagnostics[0].code,
            "scip_unresolved_call"
        );
        assert_eq!(references.len(), 1);
        assert_eq!(references[0].from_symbol, "caller-first");
    }

    #[test]
    fn coordinate_index_construction_checks_deadline() {
        let snapshot = Snapshot {
            snapshot_id: "snapshot".into(),
            syntax_epoch: 1,
            input_hash: "input".into(),
            manifest: Manifest {
                workspace_id: "test".into(),
                files: BTreeMap::new(),
                binary_files: BTreeMap::new(),
                analysis_versions: BTreeMap::new(),
                scope: "test".into(),
            },
            syntax: SyntaxFacts {
                symbols: vec![symbol("s", "input.rs", coordinate((1, 1), (1, 2)))],
                ..SyntaxFacts::default()
            },
        };
        let error = SyntaxIndexes::new(&snapshot, Instant::now())
            .err()
            .expect("an expired deadline must reject index construction");
        assert!(error.to_string().starts_with("timeout:"));
    }

    #[test]
    fn scip_loading_rejects_oversized_and_non_regular_files() {
        let temp = tempfile::tempdir().unwrap();
        let oversized = temp.path().join("oversized.scip");
        fs::File::create(&oversized)
            .unwrap()
            .set_len(MAX_SCIP_INDEX_BYTES + 1)
            .unwrap();
        let error = load_with_deadline(
            &oversized,
            Instant::now() + std::time::Duration::from_secs(5),
        )
        .err()
        .unwrap();
        assert!(error.to_string().contains("byte limit"), "{error:#}");
        let error = load_with_deadline(
            temp.path(),
            Instant::now() + std::time::Duration::from_secs(5),
        )
        .err()
        .unwrap();
        assert!(error.to_string().contains("regular file"), "{error:#}");
    }

    #[cfg(unix)]
    #[test]
    fn scip_loading_rejects_fifo_without_opening_it() {
        use std::{ffi::CString, os::unix::ffi::OsStrExt};

        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("index.fifo");
        let path_c = CString::new(path.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(path_c.as_ptr(), 0o600) }, 0);
        let started = Instant::now();
        let error = load_with_deadline(path.as_path(), started + std::time::Duration::from_secs(5))
            .err()
            .unwrap();
        assert!(error.to_string().contains("regular file"), "{error:#}");
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
    }

    #[test]
    fn legacy_typescript_utf16_is_version_bound_and_preserves_explicit_encoding() {
        let mut index = Index::new();
        let mut tool = ToolInfo::new();
        tool.name = "scip-typescript".into();
        tool.version = "0.6.0".into();
        let mut metadata = Metadata::new();
        metadata.tool_info = Some(tool).into();
        index.metadata = Some(metadata).into();
        let mut document = Document::new();
        let mut occurrence = Occurrence::new();
        occurrence.range = vec![0, 3, 8];
        let source = LineIndex::new("😀 stock()");
        let mapped = span(&occurrence, &source, position_encoding(&index, &document)).unwrap();
        assert_eq!(mapped.start, Position { line: 1, column: 6 });
        assert_eq!(
            mapped.end,
            Position {
                line: 1,
                column: 11
            }
        );
        document.position_encoding = PositionEncoding::UTF8CodeUnitOffsetFromLineStart.into();
        occurrence.range = vec![0, 5, 10];
        assert_eq!(
            span(&occurrence, &source, position_encoding(&index, &document)).unwrap(),
            mapped
        );
        document.position_encoding = protobuf::EnumOrUnknown::from_i32(0);
        index
            .metadata
            .as_mut()
            .unwrap()
            .tool_info
            .as_mut()
            .unwrap()
            .version = "unverified".into();
        assert!(span(&occurrence, &source, position_encoding(&index, &document)).is_err());
        index
            .metadata
            .as_mut()
            .unwrap()
            .tool_info
            .as_mut()
            .unwrap()
            .version = "0.6.0".into();
        document.position_encoding = protobuf::EnumOrUnknown::from_i32(99);
        assert!(span(&occurrence, &source, position_encoding(&index, &document)).is_err());
    }
}
