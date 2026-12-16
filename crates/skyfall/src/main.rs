//! Skyfall CLI & stdio MCP server binary (`skyfall`).
//!
//! Based on Freefall by walidboulanouar (MIT License).

mod mcp;

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use clap::{Parser, Subcommand, ValueEnum};
use skyfall_core::brain::{run_task, RunOptions};
use skyfall_core::config::{validate_model_policy, Config};
use skyfall_core::exclusions::ExclusionPolicy;
use skyfall_core::killswitch::KillSwitch;
use skyfall_core::platform::{InputMode, PlatformHost};
use skyfall_core::provider::PlannerProvider;
use skyfall_core::telemetry::{format_replay, timing_table};

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliMode {
    #[value(name = "dry-run")]
    DryRun,
    Background,
    Drive,
    Guide,
}

impl From<CliMode> for InputMode {
    fn from(m: CliMode) -> Self {
        match m {
            CliMode::DryRun => InputMode::DryRun,
            CliMode::Background => InputMode::Background,
            CliMode::Drive => InputMode::Drive,
            CliMode::Guide => InputMode::Guide,
        }
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "skyfall",
    version,
    about = "Skyfall desktop screen-and-action host and stdio MCP server (Windows/Linux; based on Freefall, MIT)"
)]
struct Cli {
    /// Optional explicit TOML config path
    #[arg(long, global = true)]
    config: Option<PathBuf>,

    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Debug, Subcommand)]
enum Cmd {
    /// Inspect platform backends, exclusions, env key names, and local model server
    Doctor {
        /// Send a tiny text ping to the configured provider
        #[arg(long)]
        ping: bool,
        /// Override provider spec for doctor/ping
        #[arg(long)]
        provider: Option<String>,
        /// Allow Aside/Chrome targets (off by default)
        #[arg(long)]
        allow_browser: bool,
    },
    /// Run the planner loop (dry-run by default; --live defaults to Background UIA on Windows)
    Run {
        /// Task text to perform
        #[arg(long)]
        text: String,
        /// Provider spec (e.g. openai-compatible:gpt-6.2-sol, muse:muse-spark-1.3, or fake:demo)
        #[arg(long)]
        provider: Option<String>,
        /// Decider backend (default: local)
        #[arg(long)]
        decider: Option<String>,
        /// Plan and print commands without injecting anything (default)
        #[arg(long, conflicts_with = "live")]
        dry_run: bool,
        /// Enable live execution (Background mode only; Drive mode stays OFF)
        #[arg(long)]
        live: bool,
        /// Skip interactive live confirmation prompt
        #[arg(long)]
        yes_live: bool,
        /// Execution mode (dry-run | background | drive | guide)
        #[arg(long, value_enum)]
        mode: Option<CliMode>,
        /// Bound target application name/process for Background mode (e.g. notepad)
        #[arg(long)]
        target_app: Option<String>,
        /// Explicit opt-in required to target Aside or Chrome
        #[arg(long)]
        allow_browser: bool,
        /// Hide additional app(s) from capture (repeatable)
        #[arg(long = "exclude-app")]
        exclude_apps: Vec<String>,
        /// Maximum planning turns
        #[arg(long)]
        max_turns: Option<usize>,
        /// Directory for JSONL timing logs
        #[arg(long)]
        runs_dir: Option<PathBuf>,
        /// Disable confirmation prompts (hard deny & exclusions still apply)
        #[arg(long)]
        no_confirm: bool,
        /// Read back target primary text via UIA after a live Background run
        #[arg(long)]
        readback: bool,
        /// Close target window without saving via UIA after a live Background run
        #[arg(long)]
        close_without_saving: bool,
        /// Suppress per-command gate output
        #[arg(long)]
        quiet: bool,
    },
    /// Print a recorded JSONL run and its per-action timing table
    Replay {
        /// Path to a .jsonl run file or runs directory (defaults to runs/)
        #[arg(default_value = "runs")]
        path: PathBuf,
    },
    /// Close a bound target window without saving via UI Automation (pointer never moves)
    UiaClose {
        /// Target app name/process (e.g. notepad)
        #[arg(long)]
        target_app: String,
        /// Explicit opt-in required to target Aside or Chrome
        #[arg(long)]
        allow_browser: bool,
    },
    /// Serve Skyfall MCP tools over JSON-RPC 2.0 stdio
    Mcp,
}

fn select_host() -> Arc<dyn PlatformHost> {
    #[cfg(target_os = "windows")]
    {
        Arc::new(skyfall_win::WindowsHost::new())
    }
    #[cfg(not(target_os = "windows"))]
    {
        Arc::new(skyfall_linux::LinuxHost::new())
    }
}

async fn cmd_doctor(
    mut cfg: Config,
    host: Arc<dyn PlatformHost>,
    ping: bool,
    provider_override: Option<String>,
    allow_browser: bool,
) -> ExitCode {
    if let Some(p) = provider_override {
        cfg.provider = p;
    }
    if allow_browser {
        cfg.allow_browser = true;
    }
    println!("skyfall {} doctor (platform={})\n", env!("CARGO_PKG_VERSION"), host.platform_id());

    let policy = ExclusionPolicy::from_env(cfg.allow_browser, cfg.exclude_apps.clone());
    println!("Platform backends:");
    let mut had_fail = false;
    for chk in host.doctor_checks(&policy) {
        println!("  {:<18} {:<8} {}", chk.name, chk.status, chk.detail);
        if chk.status == "FAIL" {
            had_fail = true;
        }
    }

    println!("\nDisplays:");
    match host.list_displays() {
        Ok(disps) => {
            for d in &disps {
                let main = if d.is_main { " main" } else { "" };
                println!(
                    "  id {}{}: origin ({:.0},{:.0}) {:.0}x{:.0} px @{}x",
                    d.display_id, main, d.x, d.y, d.width, d.height, d.scale
                );
            }
            if let Ok((cx, cy)) = host.cursor_position() {
                println!("  cursor at ({cx:.0},{cy:.0})");
            }
            if let Ok(idle) = host.desktop_idle_seconds() {
                println!("  desktop idle: {:.1} s", idle);
            }
        }
        Err(e) => {
            println!("  unavailable: {e}");
            had_fail = true;
        }
    }

    println!("\nProvider keys (env var names only, values never printed):");
    for vendor in ["openai-compatible", "ollama", "lmstudio", "vllm"] {
        match cfg.api_key_source(vendor) {
            Some(env_name) => println!("  {:<18} found in ${env_name}", vendor),
            None => {
                let names = cfg
                    .key_envs
                    .get(vendor)
                    .map(|v| v.join(" | "))
                    .unwrap_or_default();
                println!("  {:<18} unset ({names})", vendor);
            }
        }
    }

    println!(
        "\nConfigured: provider={} decider={} dry_run={} base_url={}",
        cfg.provider,
        cfg.decider,
        cfg.dry_run,
        cfg.base_url("openai-compatible")
    );

    if let Err(err) = validate_model_policy(&cfg.provider) {
        println!("Model policy: FAIL {err}");
        return ExitCode::from(2);
    }

    match PlannerProvider::from_spec(&cfg.provider, &cfg) {
        Ok(prov) => {
            match prov.list_models().await {
                Ok(models) => println!(
                    "Provider endpoint: reachable at {} ({} models)",
                    prov.endpoint_summary(),
                    models.len()
                ),
                Err(e) => {
                    println!("Provider endpoint: FAIL {e}");
                    had_fail = true;
                }
            }
            if ping {
                print!("Ping {}: ", prov.display_name());
                match prov.ping().await {
                    Ok(res) => {
                        let startup = res
                            .startup_ms
                            .map(|ms| format!(" (startup {ms:.0} ms)"))
                            .unwrap_or_default();
                        println!(
                            "ok  first token {:.0} ms, total {:.0} ms{startup}, reply {:?}",
                            res.first_token_ms,
                            res.total_ms,
                            res.text.trim()
                        );
                    }
                    Err(e) => {
                        println!("FAIL {e}");
                        had_fail = true;
                    }
                }
            }
        }
        Err(e) => {
            println!("Provider init:     FAIL {e}");
            had_fail = true;
        }
    }

    if had_fail {
        println!("\nDoctor reported one or more issues above.");
        ExitCode::from(1)
    } else {
        println!("\nAll good. Try a safe dry run: skyfall run --text \"open Notepad and type hello\"");
        ExitCode::SUCCESS
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    let mut cfg = match Config::load(cli.config.as_deref()) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::from(2);
        }
    };
    let host = select_host();

    match cli.cmd {
        Cmd::Doctor {
            ping,
            provider,
            allow_browser,
        } => cmd_doctor(cfg, host, ping, provider, allow_browser).await,

        Cmd::Replay { path } => match format_replay(&path) {
            Ok(txt) => {
                print!("{txt}");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("error: {e}");
                ExitCode::from(1)
            }
        },

        Cmd::UiaClose {
            target_app,
            allow_browser,
        } => {
            let policy = ExclusionPolicy::from_env(allow_browser || cfg.allow_browser, cfg.exclude_apps.clone());
            if let Err(err) = policy.check_target("", "", "", &target_app) {
                eprintln!("refused: {err}");
                return ExitCode::from(2);
            }
            let before = host.cursor_position().ok();
            let mut ex = match host.create_background_executor() {
                Ok(e) => e,
                Err(e) => {
                    eprintln!("error: {e}");
                    return ExitCode::from(1);
                }
            };
            if let Err(e) = ex.bind_target(&target_app, &policy) {
                eprintln!("error: {e}");
                return ExitCode::from(1);
            }
            match ex.close_without_saving(&policy) {
                Ok(via) => {
                    let after = host.cursor_position().ok();
                    println!("UIA_CLOSE={via} pointer_moved={}", before != after);
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("error: {e}");
                    ExitCode::from(1)
                }
            }
        }

        Cmd::Mcp => match mcp::serve_stdio(cfg, host).await {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("mcp error: {e}");
                ExitCode::from(1)
            }
        },

        Cmd::Run {
            text,
            provider,
            decider,
            dry_run: _,
            live,
            yes_live,
            mode,
            target_app,
            allow_browser,
            exclude_apps,
            max_turns,
            runs_dir,
            no_confirm,
            readback,
            close_without_saving,
            quiet,
        } => {
            if let Some(p) = provider {
                cfg.provider = p;
            }
            if let Some(d) = decider {
                cfg.decider = d;
            }
            if let Some(r) = runs_dir {
                cfg.runs_dir = r;
            }
            if !exclude_apps.is_empty() {
                cfg.exclude_apps.extend(exclude_apps);
            }
            if allow_browser {
                cfg.allow_browser = true;
            }

            let eff_mode: InputMode = match (live, mode) {
                (false, Some(CliMode::Drive)) | (true, Some(CliMode::Drive)) => {
                    eprintln!("refused: Drive mode (SendInput) is OFF by default and disabled. Use --mode background --target-app <app>.");
                    return ExitCode::from(2);
                }
                (false, Some(m)) => m.into(),
                (false, None) => InputMode::DryRun,
                (true, Some(m)) => m.into(),
                (true, None) => InputMode::Background,
            };

            if live && eff_mode == InputMode::DryRun {
                eprintln!("error: --live conflicts with --mode dry-run");
                return ExitCode::from(2);
            }

            let policy = ExclusionPolicy::from_env(cfg.allow_browser, cfg.exclude_apps.clone());
            if let Some(ref app) = target_app {
                if let Err(err) = policy.check_target("", "", "", app) {
                    eprintln!("refused: {err}");
                    return ExitCode::from(2);
                }
            }
            if eff_mode == InputMode::Background && target_app.is_none() {
                eprintln!("error: Background mode requires --target-app <app> (e.g. --target-app notepad)");
                return ExitCode::from(2);
            }

            let prov = match PlannerProvider::from_spec(&cfg.provider, &cfg) {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("error: {e}");
                    return ExitCode::from(2);
                }
            };

            if live && !yes_live {
                eprintln!("refused: live Background mode requires --yes-live in non-interactive shells (Esc twice always stops)");
                return ExitCode::from(2);
            }

            let ks = KillSwitch::default();
            // Global Esc-twice hook: REQUIRED for live mode (refuse to start if hook cannot be installed).
            let monitor = if live {
                match host.start_input_monitor(
                    ks.clone(),
                    Box::new(|| {
                        eprintln!("[KILL SWITCH] Esc pressed twice — stopping Skyfall and releasing held keys");
                    }),
                ) {
                    Ok(m) => {
                        println!("input monitor on: Esc twice within 1 s stops everything");
                        Some(m)
                    }
                    Err(e) => {
                        eprintln!("refusing --live: could not install Esc-twice hook: {e}");
                        return ExitCode::from(2);
                    }
                }
            } else {
                None
            };

            let mut bg_exec = if eff_mode == InputMode::Background {
                let target = target_app.as_deref().unwrap();
                match host.create_background_executor() {
                    Ok(mut ex) => match ex.bind_target(target, &policy) {
                        Ok(win) => {
                            println!(
                                "background UIA target: {} (hwnd=0x{:x}, title={:?})",
                                win.process_name, win.hwnd, win.title
                            );
                            Some(ex)
                        }
                        Err(e) => {
                            if let Some(m) = monitor {
                                m.stop();
                            }
                            eprintln!("refused/unavailable target: {e}");
                            return ExitCode::from(2);
                        }
                    },
                    Err(e) => {
                        if let Some(m) = monitor {
                            m.stop();
                        }
                        eprintln!("background executor error: {e}");
                        return ExitCode::from(2);
                    }
                }
            } else {
                None
            };

            println!(
                "skyfall {} | mode={} | provider={} decider={}",
                env!("CARGO_PKG_VERSION"),
                eff_mode.as_str(),
                prov.display_name(),
                cfg.decider
            );

            let opts = RunOptions {
                mode: eff_mode,
                target_app: target_app.clone(),
                max_turns: max_turns.unwrap_or(if eff_mode == InputMode::DryRun { 2 } else { cfg.max_turns }),
                confirmations: cfg.confirmations && !no_confirm,
                allow_browser: cfg.allow_browser,
                quiet,
            };

            let cursor_before = host.cursor_position().ok();

            // Run the planner loop while retaining access to bg_exec for optional readback / close.
            let res = run_task(
                &text,
                &cfg,
                &*host,
                &prov,
                &opts,
                ks.clone(),
                bg_exec.take(),
                |line| println!("{line}"),
            )
            .await;

            let cursor_after = host.cursor_position().ok();
            if eff_mode == InputMode::Background {
                println!(
                    "pointer check: before={:?} after={:?} moved={}",
                    cursor_before,
                    cursor_after,
                    cursor_before != cursor_after
                );
            }

            if eff_mode == InputMode::Background && (readback || close_without_saving) {
                if let Some(ref target) = target_app {
                    if let Ok(mut ex) = host.create_background_executor() {
                        if ex.bind_target(target, &policy).is_ok() {
                            if readback {
                                match ex.read_primary_text(&policy) {
                                    Ok(txt) => println!("UIA_READBACK={txt:?}"),
                                    Err(e) => eprintln!("UIA_READBACK_ERROR={e}"),
                                }
                            }
                            if close_without_saving {
                                match ex.close_without_saving(&policy) {
                                    Ok(via) => println!("UIA_CLOSE={via}"),
                                    Err(e) => eprintln!("UIA_CLOSE_ERROR={e}"),
                                }
                            }
                        }
                    }
                }
            }

            if let Some(m) = monitor {
                m.stop();
            }

            println!(
                "\nresult: {} after {} turn(s), {} command(s){}{}",
                res.status,
                res.turns,
                res.commands,
                if res.summary.is_empty() {
                    String::new()
                } else {
                    format!(": {}", res.summary)
                },
                res.error
                    .as_ref()
                    .map(|e| format!(" [{e}]"))
                    .unwrap_or_default()
            );
            if !res.timings.is_empty() {
                println!("\n{}", timing_table(&res.timings));
            }
            if let Some(startup_ms) = res.startup_ms {
                let first_total = res
                    .timings
                    .first()
                    .and_then(|t| t.total_ms)
                    .map(|t| format!(" | first-turn total incl. startup: {:.0} ms", startup_ms + t))
                    .unwrap_or_default();
                println!("provider startup: {startup_ms:.0} ms{first_total}");
            }
            println!("capture: {} grabs, {} kept by change gate", res.grabs, res.kept);
            if let Some(lp) = &res.log_path {
                println!("log: {lp}");
            }

            if matches!(res.status.as_str(), "done" | "max_turns") {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(1)
            }
        }
    }
}
