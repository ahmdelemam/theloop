//! the-loop CLI — thin entrypoint. Commands land per phase:
//! `serve | run | status | cancel | approve | models`.

use std::path::PathBuf;

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "the-loop", version, about = "the-loop agent harness")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// List models available from the configured LLM provider.
    Models {
        /// Path to config/llm.yaml
        #[arg(long, default_value = "config/llm.yaml")]
        config: PathBuf,
        /// Override the provider from config (commandcode | openai_compatible)
        #[arg(long)]
        provider: Option<String>,
    },
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    match run(cli.command).await {
        Ok(()) => {}
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(1);
        }
    }
}

async fn run(command: Command) -> anyhow::Result<()> {
    match command {
        Command::Models { config, provider } => {
            let mut cfg =
                the_loop_llm::LlmConfig::from_file(&config).map_err(anyhow::Error::msg)?;
            if let Some(p) = provider {
                cfg.provider = p;
            }
            let provider = the_loop_llm::build_provider(&cfg).map_err(anyhow::Error::msg)?;
            let models = provider.list_models().await.map_err(anyhow::Error::msg)?;
            if models.is_empty() {
                println!("(no models reported)");
                return Ok(());
            }
            println!("{:<40} {:<14} CAPABILITIES", "MODEL", "CONTEXT");
            for m in models {
                let ctx = m
                    .context_length
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "-".to_string());
                println!("{:<40} {:<14} {}", m.id, ctx, m.capabilities.join(", "));
            }
            Ok(())
        }
    }
}
