//! Command-line entry point for Thoth's display-free runtime.

mod file_viewer;
mod table_output;
mod utils;

use std::ffi::OsString;

use clap::{Arg, ArgAction, ArgMatches, Command, value_parser};
use clap_complete::{Shell, generate};
use serde_json::{Map, Value};
use thoth_plugin_sdk::cli::{CliArgKind, CliInvocation, CliSchema, PluginCli};

use crate::{headless::HeadlessRuntime, plugin::plugin_ui_host::PluginCore, settings::Settings};

/// Fully rendered output from one CLI invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliOutput {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Return whether an argument selects a built-in or discovered CLI command.
pub fn is_known_command(argument: &str, plugin_ids: &[String]) -> bool {
    argument.starts_with('-')
        || matches!(
            argument,
            "plugins" | "completions" | "search" | "graph" | "analyze" | "help"
        )
        || plugin_ids.iter().any(|id| id == argument)
}

/// Discover plugin command IDs for resolving a command/file name collision.
pub fn discover_command_ids(settings: Settings) -> Result<Vec<String>, String> {
    let mut runtime = HeadlessRuntime::new(settings);
    runtime.discover_cli_plugins()?;
    Ok(runtime
        .cli_schemas()
        .into_iter()
        .map(|schema| schema.id)
        .collect())
}

enum Action {
    ListCliPlugins,
    Plugin {
        plugin_id: String,
        invocation: CliInvocation,
    },
    Completions(Shell),
    QueryFile(Vec<String>, String),
    Convert {
        files: Vec<String>,
        to: String,
        out_dir: Option<String>,
        sql: Option<String>,
    },
    SearchFile {
        file: String,
        query: String,
        limit: usize,
    },
    GraphFile {
        file: String,
        layout: thoth_core::json_graph::GraphLayout,
        format: String,
        depth: usize,
    },
    AnalyzeFile {
        file: String,
        schema_only: bool,
        ask: Option<String>,
    },
}

/// Parse and run a CLI invocation without initializing a native window.
pub fn run<I, T>(args: I, settings: Settings) -> CliOutput
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    run_with(args, || settings)
}

/// Load settings, discover plugin command schemas, then parse and run a CLI
/// invocation. Discovery also runs for help and completion generation.
pub fn run_with<I, T, F>(args: I, load_settings: F) -> CliOutput
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
    F: FnOnce() -> Settings,
{
    let mut runtime = HeadlessRuntime::new(load_settings());
    if let Err(error) = runtime.discover_cli_plugins() {
        return CliOutput {
            exit_code: 1,
            stdout: String::new(),
            stderr: format!("{error}\n"),
        };
    }
    let schemas = runtime.cli_schemas();
    let parser = command(&schemas);
    let action = match parse(args, parser, &schemas) {
        Ok(action) => action,
        Err(error) => return utils::clap_error(error),
    };

    match action {
        Action::Completions(shell) => completion_output(shell, command(&schemas)),
        Action::ListCliPlugins => cli_plugins_output(&schemas),
        Action::Plugin {
            plugin_id,
            invocation,
        } => plugin_output(runtime.run_cli(&plugin_id, &invocation)),
        Action::QueryFile(files, sql) => file_viewer::action(&files, &sql),
        Action::Convert {
            files,
            to,
            out_dir,
            sql,
        } => convert_action(&files, &to, out_dir.as_deref(), sql.as_deref()),
        Action::SearchFile { file, query, limit } => search_file_action(&file, &query, limit),
        Action::GraphFile {
            file,
            layout,
            format,
            depth,
        } => graph_file_action(&file, layout, &format, depth),
        Action::AnalyzeFile {
            file,
            schema_only,
            ask,
        } => analyze_file_action(&file, schema_only, ask.as_deref()),
    }
}

fn convert_action(
    files: &[String],
    to: &str,
    out_dir: Option<&str>,
    sql: Option<&str>,
) -> CliOutput {
    use std::path::{Path, PathBuf};
    use thoth_core::file::convert::{ExportFormat, convert_batch};

    let format = match ExportFormat::from_name(to) {
        Ok(f) => f,
        Err(e) => {
            return CliOutput {
                exit_code: 1,
                stdout: String::new(),
                stderr: format!("{e}\n"),
            };
        }
    };
    let inputs: Vec<PathBuf> = files.iter().map(PathBuf::from).collect();
    let dir = out_dir.map(Path::new).unwrap_or_else(|| Path::new("."));
    match convert_batch(&inputs, dir, format, sql) {
        Ok(outputs) => {
            let lines: Vec<String> = outputs.iter().map(|p| p.display().to_string()).collect();
            CliOutput {
                exit_code: 0,
                stdout: format!("{}\n", lines.join("\n")),
                stderr: String::new(),
            }
        }
        Err(e) => CliOutput {
            exit_code: 1,
            stdout: String::new(),
            stderr: format!("{e}\n"),
        },
    }
}

/// Run with explicit live plugin adapters, used by the WASM registry and tests.
pub fn run_with_plugins<I, T>(
    args: I,
    settings: Settings,
    core_plugins: Vec<Box<dyn PluginCore>>,
    cli_plugins: Vec<Box<dyn PluginCli>>,
) -> CliOutput
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let runtime = HeadlessRuntime::with_adapters(settings, core_plugins, cli_plugins);
    let schemas = runtime.cli_schemas();
    let cli = command(&schemas);
    let action = match parse(args, cli, &schemas) {
        Ok(action) => action,
        Err(error) => return utils::clap_error(error),
    };

    match action {
        Action::Completions(shell) => completion_output(shell, command(&schemas)),
        Action::ListCliPlugins => cli_plugins_output(&schemas),
        Action::Plugin {
            plugin_id,
            invocation,
        } => plugin_output(runtime.run_cli(&plugin_id, &invocation)),
        Action::QueryFile(files, sql) => file_viewer::action(&files, &sql),
        Action::Convert {
            files,
            to,
            out_dir,
            sql,
        } => convert_action(&files, &to, out_dir.as_deref(), sql.as_deref()),
        Action::SearchFile { file, query, limit } => search_file_action(&file, &query, limit),
        Action::GraphFile {
            file,
            layout,
            format,
            depth,
        } => graph_file_action(&file, layout, &format, depth),
        Action::AnalyzeFile {
            file,
            schema_only,
            ask,
        } => analyze_file_action(&file, schema_only, ask.as_deref()),
    }
}

fn command(schemas: &[CliSchema]) -> Command {
    let mut command = Command::new("thoth")
        .version(env!("CARGO_PKG_VERSION"))
        .about("Explore data from the terminal or desktop")
        .subcommand_required(true)
        .after_help("Plugin commands: thoth <plugin-id> <subcommand> [options]")
        .subcommand(Command::new("plugins").about("List available CLI plugin names"))
        .subcommand(
            Command::new("completions")
                .about("Generate shell completion definitions")
                .arg(
                    Arg::new("shell")
                        .required(true)
                        .value_parser(value_parser!(Shell)),
                ),
        )
        .subcommand(file_viewer::command())
        .subcommand(
            Command::new("analyze")
                .about("Infer JSON schema, field stats, anomalies, relationships, or translate NL queries")
                .arg(Arg::new("file").required(true).help("Path to the JSON or NDJSON file"))
                .arg(
                    Arg::new("schema")
                        .long("schema")
                        .action(ArgAction::SetTrue)
                        .help("Emit only the inferred JSON Schema"),
                )
                .arg(
                    Arg::new("ask")
                        .long("ask")
                        .value_name("QUESTION")
                        .help("Translate a natural-language question into SQL"),
                ),
        )
        .subcommand(
            Command::new("graph")
                .about("Export a JSON file as an SVG, Mermaid flowchart, or node-graph JSON")
                .arg(
                    Arg::new("file")
                        .required(true)
                        .help("Path to the JSON file"),
                )
                .arg(
                    Arg::new("layout")
                        .long("layout")
                        .default_value("tree")
                        .value_parser(["tree", "mindmap"]),
                )
                .arg(
                    Arg::new("format")
                        .long("format")
                        .default_value("svg")
                        .value_parser(["svg", "mermaid", "json"]),
                )
                .arg(
                    Arg::new("depth")
                        .long("depth")
                        .default_value("5")
                        .value_parser(value_parser!(usize)),
                ),
        )
        .subcommand(
            Command::new("search")
                .about("Full-text BM25 search over a local file")
                .arg(Arg::new("file").required(true).help("Path to the file"))
                .arg(
                    Arg::new("query")
                        .required(true)
                        .help(r#"Search query (supports phrases, AND/OR, -term, field:term, field:"quoted phrase")"#),
                )
                .arg(
                    Arg::new("limit")
                        .long("limit")
                        .short('n')
                        .default_value("20")
                        .value_parser(value_parser!(usize)),
                ),
        )
        .subcommand(
            Command::new("convert")
                .about("Convert files between JSON, NDJSON, CSV, and Parquet")
                .arg(
                    Arg::new("files")
                        .required(true)
                        .num_args(1..)
                        .value_name("FILE"),
                )
                .arg(
                    Arg::new("to")
                        .long("to")
                        .required(true)
                        .value_name("FORMAT")
                        .help("Output format: json, ndjson, csv, parquet"),
                )
                .arg(
                    Arg::new("out-dir")
                        .long("out-dir")
                        .value_name("DIR")
                        .help("Output directory (defaults to current directory)"),
                )
                .arg(
                    Arg::new("sql")
                        .long("sql")
                        .value_name("QUERY")
                        .help("Optional SQL SELECT over table `data` to filter/shape output"),
                ),
        );

    for schema in schemas {
        let mut plugin = Command::new(schema.id.clone())
            .about(schema.about.clone())
            .subcommand_required(true);
        if !schema.examples.is_empty() {
            plugin = plugin.after_help(format_examples(&schema.examples));
        }
        for declared in &schema.subcommands {
            let mut subcommand = Command::new(declared.name.clone()).about(declared.about.clone());
            if !declared.examples.is_empty() {
                subcommand = subcommand.after_help(format_examples(&declared.examples));
            }
            for declared_arg in &declared.args {
                let mut arg = Arg::new(declared_arg.id.clone())
                    .help(declared_arg.help.clone())
                    .required(declared_arg.required);
                arg = match &declared_arg.kind {
                    CliArgKind::Positional { value_name } => arg.value_name(value_name.clone()),
                    CliArgKind::Option {
                        long,
                        short,
                        value_name,
                    } => {
                        let arg = arg.long(long.clone()).value_name(value_name.clone());
                        short.map_or(arg.clone(), |short| arg.short(short))
                    }
                    CliArgKind::Flag { long, short } => {
                        let arg = arg.long(long.clone()).action(ArgAction::SetTrue);
                        short.map_or(arg.clone(), |short| arg.short(short))
                    }
                };
                subcommand = subcommand.arg(arg);
            }
            plugin = plugin.subcommand(subcommand);
        }
        command = command.subcommand(plugin);
    }
    command
}

fn format_examples(examples: &[String]) -> String {
    format!("Examples:\n  {}", examples.join("\n  "))
}

fn parse<I, T>(args: I, command: Command, schemas: &[CliSchema]) -> Result<Action, clap::Error>
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let matches = command.try_get_matches_from(args)?;
    let Some((top_level, matches)) = matches.subcommand() else {
        unreachable!("clap requires a top-level subcommand");
    };
    match top_level {
        "plugins" => Ok(Action::ListCliPlugins),
        "completions" => Ok(Action::Completions(
            *matches
                .get_one::<Shell>("shell")
                .expect("shell is required by clap"),
        )),
        "query-file" => Ok(file_viewer::parse(matches)),
        "analyze" => Ok(Action::AnalyzeFile {
            file: matches
                .get_one::<String>("file")
                .expect("file is required")
                .clone(),
            schema_only: matches.get_flag("schema"),
            ask: matches.get_one::<String>("ask").cloned(),
        }),
        "graph" => {
            let layout = match matches
                .get_one::<String>("layout")
                .map(String::as_str)
                .unwrap_or("tree")
            {
                "mindmap" => thoth_core::json_graph::GraphLayout::MindMap,
                _ => thoth_core::json_graph::GraphLayout::Tree,
            };
            Ok(Action::GraphFile {
                file: matches
                    .get_one::<String>("file")
                    .expect("file is required")
                    .clone(),
                layout,
                format: matches
                    .get_one::<String>("format")
                    .cloned()
                    .unwrap_or_else(|| "svg".to_string()),
                depth: *matches.get_one::<usize>("depth").unwrap_or(&5),
            })
        }
        "search" => Ok(Action::SearchFile {
            file: matches
                .get_one::<String>("file")
                .expect("file is required")
                .clone(),
            query: matches
                .get_one::<String>("query")
                .expect("query is required")
                .clone(),
            limit: *matches.get_one::<usize>("limit").unwrap_or(&20),
        }),
        "convert" => {
            let files: Vec<String> = matches
                .get_many::<String>("files")
                .unwrap_or_default()
                .cloned()
                .collect();
            let to = matches.get_one::<String>("to").cloned().unwrap_or_default();
            let out_dir = matches.get_one::<String>("out-dir").cloned();
            let sql = matches.get_one::<String>("sql").cloned();
            Ok(Action::Convert {
                files,
                to,
                out_dir,
                sql,
            })
        }
        plugin_id => parse_plugin(plugin_id, matches, schemas),
    }
}

fn parse_plugin(
    plugin_id: &str,
    matches: &ArgMatches,
    schemas: &[CliSchema],
) -> Result<Action, clap::Error> {
    let schema = schemas
        .iter()
        .find(|schema| schema.id == plugin_id)
        .expect("clap only accepts registered plugin ids");
    let (subcommand, matches) = matches
        .subcommand()
        .expect("plugin subcommands are required by clap");
    let declared = schema
        .subcommands
        .iter()
        .find(|declared| declared.name == subcommand)
        .expect("clap only accepts registered plugin subcommands");
    let mut values = Map::new();
    for arg in &declared.args {
        match arg.kind {
            CliArgKind::Flag { .. } => {
                values.insert(arg.id.clone(), Value::Bool(matches.get_flag(&arg.id)));
            }
            _ => {
                if let Some(value) = matches.get_one::<String>(&arg.id) {
                    values.insert(arg.id.clone(), Value::String(value.clone()));
                }
            }
        }
    }
    Ok(Action::Plugin {
        plugin_id: plugin_id.to_string(),
        invocation: CliInvocation {
            subcommand: subcommand.to_string(),
            values,
        },
    })
}

fn search_file_action(file: &str, query: &str, limit: usize) -> CliOutput {
    let index = match thoth_core::fts::FtsIndex::open_or_build(std::path::Path::new(file)) {
        Ok(idx) => idx,
        Err(err) => {
            return CliOutput {
                exit_code: 1,
                stdout: String::new(),
                stderr: format!("{err}\n"),
            };
        }
    };
    let records: Vec<Value> = index
        .search(query, limit)
        .into_iter()
        .map(|h| {
            serde_json::json!({
                "line": h.line_number,
                "score": (h.score * 1000.0).round() / 1000.0,
                "text": h.text,
            })
        })
        .collect();
    CliOutput {
        exit_code: 0,
        stdout: table_output::print_json(&records),
        stderr: String::new(),
    }
}

fn graph_file_action(
    file: &str,
    layout: thoth_core::json_graph::GraphLayout,
    format: &str,
    depth: usize,
) -> CliOutput {
    let raw = match std::fs::read_to_string(file) {
        Ok(s) => s,
        Err(err) => {
            return CliOutput {
                exit_code: 1,
                stdout: String::new(),
                stderr: format!("Failed to read {file}: {err}\n"),
            };
        }
    };
    let val: Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(err) => {
            return CliOutput {
                exit_code: 1,
                stdout: String::new(),
                stderr: format!("Invalid JSON in {file}: {err}\n"),
            };
        }
    };
    let graph = thoth_core::json_graph::JsonGraph::from_value(&val, depth, 250, layout);
    let stdout = match format {
        "mermaid" => graph.to_mermaid(),
        "json" => serde_json::to_string_pretty(&graph).unwrap_or_default(),
        _ => graph.to_svg(),
    };
    CliOutput {
        exit_code: 0,
        stdout: format!("{stdout}\n"),
        stderr: String::new(),
    }
}

fn analyze_file_action(file: &str, schema_only: bool, ask: Option<&str>) -> CliOutput {
    let raw = match std::fs::read_to_string(file) {
        Ok(s) => s,
        Err(err) => {
            return CliOutput {
                exit_code: 1,
                stdout: String::new(),
                stderr: format!("Failed to read {file}: {err}\n"),
            };
        }
    };
    let records: Vec<Value> = match serde_json::from_str::<Value>(&raw) {
        Ok(Value::Array(arr)) => arr,
        Ok(other) => vec![other],
        Err(_) => raw
            .lines()
            .filter(|l| !l.trim().is_empty())
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .collect(),
    };
    let report = thoth_core::json_insights::analyze_records(&records);
    if let Some(question) = ask {
        let cols: Vec<String> = report.fields.iter().map(|f| f.path.clone()).collect();
        let table = std::path::Path::new(file)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("data");
        let sql = thoth_core::json_insights::nl_to_sql(table, question, &cols);
        return CliOutput {
            exit_code: 0,
            stdout: format!("{sql}\n"),
            stderr: String::new(),
        };
    }
    let out = if schema_only {
        serde_json::to_string_pretty(&report.schema).unwrap_or_default()
    } else {
        serde_json::to_string_pretty(&report).unwrap_or_default()
    };
    CliOutput {
        exit_code: 0,
        stdout: format!("{out}\n"),
        stderr: String::new(),
    }
}

fn completion_output(shell: Shell, mut command: Command) -> CliOutput {
    let mut bytes = Vec::new();
    generate(shell, &mut command, "thoth", &mut bytes);
    CliOutput {
        exit_code: 0,
        stdout: String::from_utf8(bytes).expect("completion generators only emit UTF-8"),
        stderr: String::new(),
    }
}

fn cli_plugins_output(schemas: &[CliSchema]) -> CliOutput {
    CliOutput {
        exit_code: 0,
        stdout: schemas
            .iter()
            .map(|schema| format!("{}\n", schema.id))
            .collect(),
        stderr: String::new(),
    }
}

fn plugin_output(
    result: std::result::Result<thoth_plugin_sdk::cli::CliOutput, String>,
) -> CliOutput {
    match result {
        Ok(output) => CliOutput {
            exit_code: 0,
            stdout: table_output::print_json(&output.records),
            stderr: String::new(),
        },
        Err(error) => CliOutput {
            exit_code: 1,
            stdout: String::new(),
            stderr: format!("{error}\n"),
        },
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use thoth_plugin_sdk::cli::{
        CliArg, CliArgKind, CliInvocation, CliOutput as PluginOutput, CliSchema, CliSubcommand,
        PluginCli,
    };

    use super::{CliOutput, run, run_with_plugins};
    use crate::settings::Settings;

    struct DemoCli;

    impl PluginCli for DemoCli {
        fn cli_schema(&self) -> CliSchema {
            CliSchema {
                id: "demo".into(),
                about: "Demo plugin commands".into(),
                examples: vec!["thoth demo query --index logs".into()],
                subcommands: vec![CliSubcommand {
                    name: "query".into(),
                    about: "Query demo data".into(),
                    args: vec![
                        CliArg {
                            id: "index".into(),
                            help: "Index name".into(),
                            required: true,
                            kind: CliArgKind::Option {
                                long: "index".into(),
                                short: Some('i'),
                                value_name: "INDEX".into(),
                            },
                        },
                        CliArg {
                            id: "pretty".into(),
                            help: "Pretty output".into(),
                            required: false,
                            kind: CliArgKind::Flag {
                                long: "pretty".into(),
                                short: Some('p'),
                            },
                        },
                    ],
                    examples: vec!["thoth demo query --index logs".into()],
                }],
            }
        }

        fn run_cli(&self, invocation: &CliInvocation) -> Result<PluginOutput, String> {
            Ok(PluginOutput::one(json!({
                "command": invocation.subcommand,
                "values": invocation.values,
            })))
        }
    }

    fn disabled_settings() -> Settings {
        let mut settings = Settings::default();
        settings.plugins.enabled = false;
        settings
    }

    #[test]
    fn help_documents_plugin_command_shape() {
        let output = run(["thoth", "--help"], disabled_settings());
        assert_eq!(output.exit_code, 0);
        assert!(
            output
                .stdout
                .contains("thoth <plugin-id> <subcommand> [options]")
        );
        assert!(output.stderr.is_empty());
    }

    #[test]
    fn registered_plugin_appears_in_help_and_routes_values() {
        let help = run_with_plugins(
            ["thoth", "--help"],
            disabled_settings(),
            vec![],
            vec![Box::new(DemoCli)],
        );
        assert!(help.stdout.contains("demo"));
        assert!(help.stdout.contains("Demo plugin commands"));

        let output = run_with_plugins(
            ["thoth", "demo", "query", "--index", "logs", "--pretty"],
            disabled_settings(),
            vec![],
            vec![Box::new(DemoCli)],
        );
        assert_eq!(output.exit_code, 0);
        assert_eq!(
            output.stdout,
            concat!(
                "+---------+-------------------------+\n",
                "| command | values                  |\n",
                "+---------+-------------------------+\n",
                "| query   | index=logs; pretty=true |\n",
                "+---------+-------------------------+\n",
            )
        );
    }

    #[test]
    fn plugins_lists_only_registered_cli_command_names() {
        let output = run_with_plugins(
            ["thoth", "plugins"],
            disabled_settings(),
            vec![],
            vec![Box::new(DemoCli)],
        );

        assert_eq!(output.exit_code, 0);
        assert_eq!(output.stdout, "demo\n");
        assert!(output.stderr.is_empty());
    }

    #[test]
    fn unknown_plugin_is_a_clear_clap_error() {
        let output = run(["thoth", "missing", "query"], disabled_settings());
        assert_ne!(output.exit_code, 0);
        assert!(output.stdout.is_empty());
        assert!(output.stderr.contains("unrecognized subcommand 'missing'"));
    }

    #[test]
    fn registered_plugin_requires_a_subcommand() {
        let output = run_with_plugins(
            ["thoth", "demo"],
            disabled_settings(),
            vec![],
            vec![Box::new(DemoCli)],
        );
        assert_ne!(output.exit_code, 0);
        assert!(output.stderr.contains("subcommand"));
    }

    #[test]
    fn generates_zsh_completions() {
        let CliOutput {
            exit_code,
            stdout,
            stderr,
        } = run(["thoth", "completions", "zsh"], disabled_settings());
        assert_eq!(exit_code, 0);
        assert!(stdout.contains("#compdef thoth"));
        assert!(stderr.is_empty());
    }

    #[test]
    fn plugin_records_render_as_a_table_without_json_syntax() {
        let output = super::plugin_output(Ok(PluginOutput {
            records: vec![
                json!({ "name": "primary", "count": 2, "active": true }),
                json!({ "name": "archive", "count": null, "active": false }),
            ],
        }));

        assert!(output.stdout.contains("| active | count | name"));
        assert!(output.stdout.contains("| true   | 2     | primary"));
        assert!(output.stdout.contains("| false  | —     | archive"));
        assert!(!output.stdout.contains("\"name\""));
        assert!(!output.stdout.contains("{"));
    }

    #[test]
    fn empty_plugin_output_is_human_readable() {
        let output = super::plugin_output(Ok(PluginOutput::default()));
        assert_eq!(output.stdout, "No results.\n");
    }

    #[test]
    fn recognizes_built_in_flags_and_discovered_commands() {
        let plugins = vec!["seshat".to_string()];
        assert!(super::is_known_command("--help", &plugins));
        assert!(super::is_known_command("completions", &plugins));
        assert!(super::is_known_command("seshat", &plugins));
        assert!(!super::is_known_command("data.json", &plugins));
    }

    #[test]
    fn table_width_uses_terminal_cells() {
        assert_eq!(super::table_output::display_width("界"), 2);
        assert_eq!(super::table_output::display_width("e\u{301}"), 1);
    }
}
