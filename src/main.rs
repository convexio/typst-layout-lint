// SPDX-License-Identifier: Apache-2.0
use std::io::IsTerminal;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, ValueEnum};
use serde::Serialize;
use typst::diag::Warned;
use typst_kit::diagnostics::{
    self, DiagnosticFormat as KitDiagnosticFormat,
    termcolor::{ColorChoice, StandardStream},
};
use typst_layout::PagedDocument;
use typst_layout_lint::analyze::{CheckKind, Finding, LintConfig, analyze_document};
use typst_layout_lint::world::{FontConfig, LintWorld, SourceLocation, WorldConfig, discover_fonts};

/// Post-layout geometric linter for Typst documents.
#[derive(Debug, Parser)]
#[command(name = "typst-layout-lint", version, about)]
struct Cli {
    /// One or more Typst entry-point files to compile and inspect.
    #[arg(required = true)]
    inputs: Vec<PathBuf>,

    /// Project root directory for absolute Typst paths.
    #[arg(long)]
    root: Option<PathBuf>,

    /// Additional directories to recursively search for fonts.
    #[arg(long = "font-path", env = "TYPST_FONT_PATHS", value_delimiter = ':')]
    font_paths: Vec<PathBuf>,

    /// Do not search system fonts.
    #[arg(long)]
    ignore_system_fonts: bool,

    /// Do not load Typst's embedded fonts.
    #[arg(long)]
    ignore_embedded_fonts: bool,

    /// Custom directory for local Typst packages.
    #[arg(long, env = "TYPST_PACKAGE_PATH")]
    package_path: Option<PathBuf>,

    /// Custom directory for cached/vendored Typst packages.
    #[arg(long, env = "TYPST_PACKAGE_CACHE_PATH")]
    package_cache_path: Option<PathBuf>,

    /// Pass `key=value` pairs into `sys.inputs`.
    #[arg(long = "input", value_parser = parse_key_val)]
    sys_inputs: Vec<(String, String)>,

    /// Output format for diagnostics.
    #[arg(long, value_enum, default_value_t = OutputFormat::Human)]
    diagnostic_format: OutputFormat,

    /// Cell / vertical-border overflow tolerance in points.
    #[arg(long, default_value_t = 0.75)]
    tolerance: f64,

    /// Page-margin overflow tolerance in points (accommodates Typst optical overhang & descenders).
    #[arg(long, default_value_t = 3.0)]
    margin_tolerance: f64,

    /// Minimum horizontal intersection (pt) to flag text-to-text overlap.
    #[arg(long, default_value_t = 0.5)]
    overlap_x: f64,

    /// Minimum vertical intersection (pt) to flag text-to-text overlap.
    #[arg(long, default_value_t = 1.5)]
    overlap_y: f64,

    /// Maximum cell width (pt) considered collapsed when line count exceeds threshold.
    #[arg(long, default_value_t = 45.0)]
    max_collapsed_width: f64,

    /// Minimum visual line count in a narrow cell to flag a collapsed column.
    #[arg(long, default_value_t = 6)]
    min_collapsed_lines: usize,

    /// Maximum table width share (0.0..1.0) allowed for a single `auto` column alongside wrapping `fr` prose.
    #[arg(long, default_value_t = 0.35)]
    max_auto_col_share: f64,

    /// Minimum visual line count in an `fr` column before flagging a wide sibling `auto` column.
    #[arg(long, default_value_t = 3)]
    min_auto_bloat_prose_lines: usize,

    /// Maximum combined table width share (0.0..1.0) for all `auto` columns when an `fr` column is starved.
    #[arg(long, default_value_t = 0.60)]
    max_total_auto_share: f64,

    /// Minimum width (pt) for an `fr` prose column before combined `auto` columns are flagged as starving it.
    #[arg(long, default_value_t = 150.0)]
    min_starved_fr_width: f64,

    /// Minimum visual line count in a prose column to flag geometric column imbalance.
    #[arg(long, default_value_t = 8)]
    min_imbalance_prose_lines: usize,

    /// Maximum width ratio (`shallow_col / prose_col`) allowed next to a deeply wrapping prose column.
    #[arg(long, default_value_t = 1.5)]
    max_imbalance_width_ratio: f64,

    /// Minimum baseline-to-baseline step as a multiple of font size before flagging cramped vertical spacing.
    #[arg(long, default_value_t = 1.12)]
    min_line_step_ratio: f64,

    /// Tolerance in points below intra-cell/intra-item line spacing before flagging spacing hierarchy inversion.
    #[arg(long, default_value_t = 0.5)]
    hierarchy_tolerance: f64,

    /// Disable specific checks (repeatable).
    #[arg(long = "disable", value_enum)]
    disabled: Vec<CliCheckKind>,

    /// Print findings as warnings and exit 0 (audit mode).
    #[arg(long)]
    warn_only: bool,
}

#[derive(Debug, Copy, Clone, Eq, PartialEq, ValueEnum)]
enum OutputFormat {
    Human,
    Short,
    Json,
}

#[derive(Debug, Copy, Clone, Eq, PartialEq, ValueEnum)]
enum CliCheckKind {
    CellOverflow,
    BorderCrossing,
    TextOverlap,
    MarginOverflow,
    CollapsedColumn,
    AutoColumnBloat,
    ColumnImbalance,
    OrphanHeading,
    BlankPage,
    CrampedVerticalSpacing,
    SpacingHierarchyInversion,
}

impl From<CliCheckKind> for CheckKind {
    fn from(value: CliCheckKind) -> Self {
        match value {
            CliCheckKind::CellOverflow => CheckKind::CellOverflow,
            CliCheckKind::BorderCrossing => CheckKind::BorderCrossing,
            CliCheckKind::TextOverlap => CheckKind::TextOverlap,
            CliCheckKind::MarginOverflow => CheckKind::MarginOverflow,
            CliCheckKind::CollapsedColumn => CheckKind::CollapsedColumn,
            CliCheckKind::AutoColumnBloat => CheckKind::AutoColumnBloat,
            CliCheckKind::ColumnImbalance => CheckKind::ColumnImbalance,
            CliCheckKind::OrphanHeading => CheckKind::OrphanHeading,
            CliCheckKind::BlankPage => CheckKind::BlankPage,
            CliCheckKind::CrampedVerticalSpacing => CheckKind::CrampedVerticalSpacing,
            CliCheckKind::SpacingHierarchyInversion => CheckKind::SpacingHierarchyInversion,
        }
    }
}

#[derive(Debug, Serialize)]
struct JsonReport {
    documents: Vec<JsonDocumentReport>,
    total_findings: usize,
}

#[derive(Debug, Serialize)]
struct JsonDocumentReport {
    input: String,
    pages: usize,
    findings: Vec<JsonFinding>,
}

#[derive(Debug, Serialize)]
struct JsonFinding {
    check: CheckKind,
    page: usize,
    message: String,
    hint: Option<String>,
    location: Option<SourceLocation>,
    secondary_location: Option<SourceLocation>,
}

fn parse_key_val(s: &str) -> Result<(String, String), String> {
    let (k, v) = s.split_once('=').ok_or_else(|| format!("expected KEY=VALUE, got `{s}`"))?;
    Ok((k.to_string(), v.to_string()))
}

fn main() -> ExitCode {
    let cli = Cli::parse();

    let fonts = discover_fonts(&FontConfig {
        font_paths: cli.font_paths,
        ignore_system_fonts: cli.ignore_system_fonts,
        ignore_embedded_fonts: cli.ignore_embedded_fonts,
    });

    let world_config = WorldConfig { root: cli.root, package_path: cli.package_path, package_cache_path: cli.package_cache_path, inputs: cli.sys_inputs };

    let mut lint_config = LintConfig {
        tolerance_pt: cli.tolerance,
        margin_tolerance_pt: cli.margin_tolerance,
        overlap_x_pt: cli.overlap_x,
        overlap_y_pt: cli.overlap_y,
        max_collapsed_width_pt: cli.max_collapsed_width,
        min_collapsed_lines: cli.min_collapsed_lines,
        max_auto_col_share: cli.max_auto_col_share,
        min_auto_bloat_prose_lines: cli.min_auto_bloat_prose_lines,
        max_total_auto_share: cli.max_total_auto_share,
        min_starved_fr_width_pt: cli.min_starved_fr_width,
        min_imbalance_prose_lines: cli.min_imbalance_prose_lines,
        max_imbalance_width_ratio: cli.max_imbalance_width_ratio,
        min_line_step_ratio: cli.min_line_step_ratio,
        hierarchy_tolerance_pt: cli.hierarchy_tolerance,
        ..LintConfig::default()
    };
    for disabled in &cli.disabled {
        lint_config.disable((*disabled).into());
    }

    let color = if std::io::stderr().is_terminal() { ColorChoice::Auto } else { ColorChoice::Never };
    let mut stderr = StandardStream::stderr(color);

    let mut total_findings = 0usize;
    let mut compile_errors = false;
    let mut json_docs = Vec::new();

    for input in &cli.inputs {
        let world = match LintWorld::from_file(input, &world_config, fonts.clone()) {
            Ok(world) => world,
            Err(err) => {
                eprintln!("error: {}: {err}", input.display());
                compile_errors = true;
                continue;
            }
        };

        let Warned { output, warnings } = typst::compile::<PagedDocument>(&world);
        let document = match output {
            Ok(doc) => doc,
            Err(errors) => {
                let fmt = match cli.diagnostic_format {
                    OutputFormat::Short => KitDiagnosticFormat::Short,
                    OutputFormat::Human | OutputFormat::Json => KitDiagnosticFormat::Human,
                };
                let _ = diagnostics::emit(&mut stderr, &world, errors.iter().chain(&warnings), fmt);
                compile_errors = true;
                continue;
            }
        };

        let findings = analyze_document(&document, &lint_config);
        total_findings += findings.len();

        match cli.diagnostic_format {
            OutputFormat::Json => {
                json_docs.push(JsonDocumentReport {
                    input: input.display().to_string(),
                    pages: document.pages().len(),
                    findings: findings.iter().map(|f| to_json_finding(&world, f)).collect(),
                });
            }
            OutputFormat::Human | OutputFormat::Short => {
                if !findings.is_empty() {
                    let fmt = if cli.diagnostic_format == OutputFormat::Short { KitDiagnosticFormat::Short } else { KitDiagnosticFormat::Human };
                    let diags: Vec<_> = findings.iter().map(|f| f.to_source_diagnostic(cli.warn_only)).collect();
                    if let Err(err) = diagnostics::emit(&mut stderr, &world, &diags, fmt) {
                        eprintln!("error emitting diagnostics: {err}");
                        compile_errors = true;
                    }
                }
            }
        }
    }

    if cli.diagnostic_format == OutputFormat::Json {
        let report = JsonReport { documents: json_docs, total_findings };
        println!("{}", serde_json::to_string_pretty(&report).expect("json serialization"));
    } else if !compile_errors && total_findings == 0 {
        eprintln!("typst-layout-lint: OK ({} document(s), 0 layout issues)", cli.inputs.len());
    } else if !compile_errors {
        eprintln!("typst-layout-lint: found {total_findings} layout issue(s) across {} document(s)", cli.inputs.len());
    }

    if compile_errors || (total_findings > 0 && !cli.warn_only) { ExitCode::FAILURE } else { ExitCode::SUCCESS }
}

fn to_json_finding(world: &LintWorld, finding: &Finding) -> JsonFinding {
    JsonFinding {
        check: finding.check,
        page: finding.page,
        message: finding.message.clone(),
        hint: finding.hint.clone(),
        location: world.resolve_span(finding.span),
        secondary_location: finding.secondary_span.and_then(|s| world.resolve_span(s)),
    }
}
