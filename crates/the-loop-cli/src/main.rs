//! the-loop CLI — thin entrypoint over the Restate ingress (spec §9.4).
//!
//! Commands: `serve` (Session Virtual Object worker on :9080),
//! `run [--session ID] [--detach|--wait]` (async `/send` with idempotency
//! key), `status <id>`, `watch <id>` (polls `events(since)`), `models`.

use std::path::PathBuf;
use std::time::Duration;

use clap::{Parser, Subcommand};
use the_loop_types::{AgentEvent, SendResponse, StatusResponse, UserMessage};

#[derive(Parser)]
#[command(name = "the-loop", version, about = "the-loop agent harness")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Start the Session Virtual Object worker (Restate endpoint :9080).
    Serve {
        /// Listen address for the worker (Restate reaches it via
        /// host.docker.internal).
        #[arg(long, default_value = "0.0.0.0:9080")]
        addr: String,
        /// Register this worker as a Restate deployment before serving
        /// (dev convenience; uses the compose `extra_hosts` mapping).
        #[arg(long)]
        register: bool,
        /// Restate admin URL — deployment registration goes to the ADMIN
        /// port (server 1.6 accepts POST /deployments on :9070, not on the
        /// ingress :8080).
        #[arg(long, default_value = "http://localhost:9070")]
        admin: String,
        /// Override `config/sandbox.yaml` backend (docker | local_fs).
        #[arg(long)]
        sandbox_backend: Option<String>,
    },

    /// Submit a goal (or follow-up) to a session — async `/send`, prints
    /// session_id + invocation_id.
    Run {
        /// The user goal / follow-up message.
        goal: String,
        /// Existing session id to continue (default: new session).
        #[arg(long)]
        session: Option<String>,
        /// Agent profile (default: main).
        #[arg(long, default_value = "main")]
        agent: String,
        /// Exit right after the send (default: follow events).
        #[arg(long, conflicts_with = "wait")]
        detach: bool,
        /// Poll status silently until the run reaches a terminal status.
        #[arg(long, conflicts_with = "detach")]
        wait: bool,
        /// Restate ingress base URL.
        #[arg(long, default_value = "http://localhost:8080")]
        ingress: String,
        /// Poll interval for --wait.
        #[arg(long, default_value = "500")]
        poll_ms: u64,
        /// Execution mode: direct (default) | orchestrated (Planner → workers → Judge).
        #[arg(long, default_value = "direct")]
        mode: String,
    },

    /// Show the durable status of a session.
    Status {
        /// Session id.
        id: String,
        #[arg(long, default_value = "http://localhost:8080")]
        ingress: String,
    },

    /// Stream events for a session until it reaches a terminal status.
    Watch {
        /// Session id.
        id: String,
        #[arg(long, default_value = "http://localhost:8080")]
        ingress: String,
        #[arg(long, default_value = "500")]
        poll_ms: u64,
        /// Resume from a sequence number (default: all events).
        #[arg(long, default_value = "0")]
        since: u64,
    },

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
        Command::Serve {
            addr,
            register,
            admin,
            sandbox_backend,
        } => {
            let repo_root = std::env::current_dir()?;
            let app = if let Some(backend) = sandbox_backend {
                the_loop_restate::AppState::load_with_sandbox_backend(&repo_root, &backend)
                    .map_err(anyhow::Error::msg)?
            } else {
                the_loop_restate::AppState::load(&repo_root).map_err(anyhow::Error::msg)?
            };
            let mcp_cfg = the_loop_harness::McpConfig::load(&repo_root.join("config/mcp.yaml"))
                .map_err(anyhow::Error::msg)?;
            let mcp = the_loop_harness::McpManager::connect_all(&mcp_cfg)
                .await
                .map_err(anyhow::Error::msg)?;
            app.set_mcp(mcp.registration().clone());
            let addr: std::net::SocketAddr = addr.parse()?;
            let mut serve = tokio::spawn(async move {
                the_loop_restate::serve(app, addr).await;
            });
            if register {
                // Restate dials the deployment URI during registration to
                // discover the service — the worker must already be
                // listening. Serve first (spawned above), then register with
                // a short retry loop for the bind.
                let port = addr.port();
                let uri = format!("http://host.docker.internal:{port}");
                let client = reqwest::Client::new();
                let mut last_err = String::new();
                let mut ok = false;
                for attempt in 0..10 {
                    let resp = client
                        .post(format!("{}/deployments", admin.trim_end_matches('/')))
                        .json(&serde_json::json!({ "uri": uri, "force": true }))
                        .send()
                        .await?;
                    if resp.status().is_success() {
                        ok = true;
                        println!("registered deployment {uri} with {admin}");
                        break;
                    }
                    last_err = format!(
                        "{} {}",
                        resp.status(),
                        resp.text().await.unwrap_or_default()
                    );
                    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                    let _ = attempt;
                }
                if !ok {
                    anyhow::bail!("deployment registration failed: {last_err}");
                }
            }
            println!("the-loop worker listening on {addr}");
            tokio::select! {
                res = &mut serve => {
                    res?;
                }
                _ = tokio::signal::ctrl_c() => {
                    eprintln!("shutting down");
                    serve.abort();
                }
            }
            mcp.shutdown().await;
            Ok(())
        }
        Command::Run {
            goal,
            session,
            agent,
            detach,
            wait,
            ingress,
            poll_ms,
            mode,
        } => {
            let session_id = session.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            let client = reqwest::Client::new();
            let url = format!(
                "{}/Session/{session_id}/submit/send",
                ingress.trim_end_matches('/')
            );
            let idempotency_key = uuid::Uuid::new_v4().to_string();
            let resp = client
                .post(&url)
                .header("idempotency-key", &idempotency_key)
                .json(&UserMessage {
                    text: goal.clone(),
                    agent: Some(agent),
                    overrides: None,
                    mode: match mode.as_str() {
                        "orchestrated" => Some(the_loop_types::SessionMode::Orchestrated),
                        _ => None,
                    },
                })
                .send()
                .await?;
            if !resp.status().is_success() {
                anyhow::bail!("submit failed: {} {}", resp.status(), resp.text().await?);
            }
            let send: SendResponse = resp.json().await?;
            println!(
                "session_id={session_id} invocation_id={}",
                send.invocation_id
            );

            if detach {
                return Ok(());
            }
            if wait {
                return wait_terminal(&client, &ingress, &session_id, poll_ms).await;
            }
            watch(&client, &ingress, &session_id, poll_ms, 0).await
        }
        Command::Status { id, ingress } => {
            let status = fetch_status(&reqwest::Client::new(), &ingress, &id).await?;
            print_status(&status);
            Ok(())
        }
        Command::Watch {
            id,
            ingress,
            poll_ms,
            since,
        } => watch(&reqwest::Client::new(), &ingress, &id, poll_ms, since).await,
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

async fn fetch_status(
    client: &reqwest::Client,
    ingress: &str,
    id: &str,
) -> anyhow::Result<StatusResponse> {
    let url = format!("{}/Session/{id}/status", ingress.trim_end_matches('/'));
    let resp = client.get(&url).send().await?;
    if !resp.status().is_success() {
        anyhow::bail!(
            "status fetch failed: {} {}",
            resp.status(),
            resp.text().await?
        );
    }
    Ok(resp.json().await?)
}

fn print_status(s: &StatusResponse) {
    println!(
        "session_id={} status={} turn={} cost_usd={:.6} event_seq={}",
        s.session_id, s.status, s.turn, s.cost_usd, s.event_seq
    );
    if let Some(sandbox) = &s.sandbox {
        println!("sandbox={} workspace={}", sandbox.name, sandbox.workspace);
    }
    if let Some(ans) = &s.final_answer {
        println!("answer:\n{ans}");
    }
    if let Some(err) = &s.error {
        println!("error:\n{err}");
    }
}

/// Poll status until the run submitted by THIS command reaches a terminal
/// status, then print the outcome (CLI `--wait`). On Restate 1.6 there is no
/// public invocation-attach HTTP route, so waiting polls the shared status
/// handler instead (documented deviation). The status alone is not enough:
/// after a follow-up submit, the previous run's terminal status is still
/// visible until the new run checkpoints — so we wait for the event sequence
/// to advance PAST the pre-submit value AND for a terminal status.
async fn wait_terminal(
    client: &reqwest::Client,
    ingress: &str,
    id: &str,
    poll_ms: u64,
) -> anyhow::Result<()> {
    let start_seq = fetch_status(client, ingress, id).await?.event_seq;
    loop {
        let status = fetch_status(client, ingress, id).await?;
        if status.event_seq > start_seq && status.is_terminal() {
            print_status(&status);
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(poll_ms)).await;
    }
}

/// Stream events (`events(since)`) until the session hits a terminal status.
async fn watch(
    client: &reqwest::Client,
    ingress: &str,
    id: &str,
    poll_ms: u64,
    mut since: u64,
) -> anyhow::Result<()> {
    let events_url = format!("{}/Session/{id}/events", ingress.trim_end_matches('/'));
    loop {
        let status = fetch_status(client, ingress, id).await?;
        // Events arrive via POST (the `since` argument travels in the body).
        let resp = client
            .post(&events_url)
            .body(serde_json::to_string(&since)?)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .send()
            .await;
        match resp {
            Ok(r) if r.status().is_success() => {
                let events: Vec<AgentEvent> = r.json().await?;
                for ev in events.iter() {
                    println!("{}", render_event(ev));
                }
                // The wire format (plan) returns events without seq numbers;
                // when the ring has not overflowed, seq == index + 1, so
                // advancing by the count keeps the cursor exact. A ring that
                // dropped entries (>500 events) may repeat a few events —
                // harmless for an interactive watch.
                since = since.saturating_add(events.len() as u64);
            }
            Ok(_) | Err(_) => {} // events may not be available yet — retry
        }
        if status.is_terminal() {
            print_status(&status);
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(poll_ms)).await;
    }
}

fn render_event(ev: &AgentEvent) -> String {
    match ev {
        AgentEvent::TurnStarted { turn } => format!("▶ turn {turn} started"),
        AgentEvent::AssistantMessage { turn, text_preview } => {
            format!("🤖 turn {turn}: {text_preview}")
        }
        AgentEvent::ToolStarted {
            id,
            name,
            input_preview,
        } => {
            format!("🔧 {name} ({id}): {input_preview}")
        }
        AgentEvent::ToolFinished {
            id,
            is_error,
            duration_ms,
            output_preview,
        } => format!(
            "✔ {id} ({}ms{}): {output_preview}",
            duration_ms,
            if *is_error { ", error" } else { "" }
        ),
        AgentEvent::ApprovalRequested {
            awakeable_id,
            action,
            risk,
        } => format!("✋ approval {awakeable_id}: {action} ({risk})"),
        AgentEvent::SubagentStarted {
            subagent_id,
            agent_type,
        } => format!("🤝 subagent {subagent_id} ({agent_type}) started"),
        AgentEvent::SubagentFinished {
            subagent_id,
            status,
        } => {
            format!("🤝 subagent {subagent_id} finished: {status}")
        }
        AgentEvent::Compacted {
            before_tokens,
            after_tokens,
        } => format!("🗜 context compacted {before_tokens} → {after_tokens} tokens"),
        AgentEvent::Usage {
            turn,
            usage,
            cost_usd,
        } => format!(
            "💰 turn {turn}: {} in / {} out — ${cost_usd:.6}",
            usage.total_input(),
            usage.output_tokens
        ),
        AgentEvent::Finished { status } => format!("🏁 finished: {status}"),
    }
}
