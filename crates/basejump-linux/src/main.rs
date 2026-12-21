mod hyprland;

use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::Arc;

use basejump_core::platform::ConfirmationHandler;
use basejump_core::{Agent, Config, ConfirmDecision, ConfirmRequest, OpenAiClient, TurnOutcome};

struct TerminalConfirm;

impl ConfirmationHandler for TerminalConfirm {
    fn confirm(&self, request: &ConfirmRequest) -> ConfirmDecision {
        eprint!(
            "\n[CONFIRM] {} ({}){}\nAllow? [y/N]: ",
            request.action_summary,
            request.reason,
            request
                .target_label
                .as_deref()
                .map(|l| format!(" [target: {l}]"))
                .unwrap_or_default()
        );
        let _ = io::stderr().flush();
        let mut line = String::new();
        if io::stdin().read_line(&mut line).is_ok() {
            let trimmed = line.trim().to_ascii_lowercase();
            if trimmed == "y" || trimmed == "yes" {
                return ConfirmDecision::Allow;
            }
        }
        ConfirmDecision::Deny
    }
}

fn print_usage() {
    eprintln!(
        "Usage:\n  basejump [--config <path>] check-config\n  basejump [--config <path>] run <prompt>"
    );
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let mut args = std::env::args().skip(1).peekable();
    let mut config_path: Option<PathBuf> = None;

    while let Some(arg) = args.peek() {
        if arg == "--config" {
            args.next();
            let p = args.next().ok_or("missing path after --config")?;
            config_path = Some(basejump_core::config::expand_tilde(&p));
        } else {
            break;
        }
    }

    let Some(cmd) = args.next() else {
        print_usage();
        std::process::exit(2);
    };

    let cfg_path = config_path.unwrap_or_else(Config::default_path);

    match cmd.as_str() {
        "check-config" => {
            let cfg = Config::load_from_path(&cfg_path)?;
            println!(
                "Config OK: planner={} @ {} (space={:?}, brain={})",
                cfg.planner.model,
                cfg.planner.base_url,
                cfg.planner.coordinate_space,
                cfg.resolved_brain_dir().display()
            );
        }
        "run" => {
            let prompt = args.collect::<Vec<_>>().join(" ");
            if prompt.trim().is_empty() {
                print_usage();
                std::process::exit(2);
            }
            let cfg = Config::load_from_path(&cfg_path)?;
            let platform = Arc::new(hyprland::HyprlandPlatform::new());
            let llm = Arc::new(OpenAiClient::new(cfg.planner.clone())?);
            let mut agent =
                Agent::new(cfg, platform, llm).with_confirmation_handler(Arc::new(TerminalConfirm));

            match agent.run_turn(&prompt).await? {
                TurnOutcome::Done(summary) => println!("{summary}"),
                TurnOutcome::Ask(question) => println!("[ASK] {question}"),
                TurnOutcome::Aborted => eprintln!("[ABORTED]"),
                TurnOutcome::MaxStepsReached(n) => eprintln!("[MAX STEPS] Stopped after {n} steps"),
            }
        }
        _ => {
            print_usage();
            std::process::exit(2);
        }
    }

    Ok(())
}
