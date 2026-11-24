//! the-loop CLI — thin entrypoint over the Restate ingress (spec §9.4).
//!
//! Commands: `serve` (Session Virtual Object worker on :9080),
//! `run [--session ID] [--detach|--wait]` (async `/send` with idempotency
//! key), `status <id>`, `watch <id>` (polls `events(since)`), `models`.

use std::path::PathBuf;
use std::time::Duration;

mod eval;

use clap::{Parser, Subcommand};
use the_loop_types::{AgentEvent, SendResponse, StatusResponse, TaskBudget, UserMessage};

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
        /// Liveness/readiness address (`GET /health`).
        #[arg(long, default_value = "0.0.0.0:9090")]
        health_addr: String,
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
        /// Cumulative budget for this task, e.g.
        /// `turns=20,tokens=150k,cost=1.5,secs=1800`. Keys: turns, tokens
        /// (accepts k/m), cost (USD), secs. Applied on the first submit and
        /// persisted with the session.
        #[arg(long)]
        budget: Option<String>,
    },

    /// Approve or reject the session's pending action.
    Approve {
        id: String,
        #[arg(long, default_value = "http://localhost:8080")]
        ingress: String,
        /// Approve the pending action.
        #[arg(long, conflicts_with = "no")]
        yes: bool,
        /// Reject the pending action.
        #[arg(long, conflicts_with = "yes")]
        no: bool,
        #[arg(long)]
        reason: Option<String>,
        /// Allow this tool for the rest of the session.
        #[arg(long)]
        remember: bool,
    },

    /// Cancel the in-flight invocation for a session.
    Cancel {
        id: String,
        /// Restate admin URL.
        #[arg(long, default_value = "http://localhost:9070")]
        admin: String,
    },

    /// Run a command-grader suite and write JSONL plus a markdown report.
    Eval {
        #[arg(long, default_value = "evals/suites/smoke.yaml")]
        suite: String,
        #[arg(long, default_value = "eval-results/latest")]
        out: String,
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

fn init_tracing() {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    // Stdout JSON logs in every environment. An OTLP collector is not wired:
    // the GenAI fields are on these events, which a collector can scrape.
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .json()
        .try_init();
}

#[tokio::main]
async fn main() {
    init_tracing();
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
            health_addr,
            register,
            admin,
            sandbox_backend,
        } => {
            let repo_root = match std::env::var("THE_LOOP_CONFIG_DIR") {
                Ok(dir) if !dir.is_empty() => PathBuf::from(dir)
                    .parent()
                    .unwrap_or(std::path::Path::new("."))
                    .to_path_buf(),
                _ => std::env::current_dir()?,
            };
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
            let artifacts = repo_root.join("artifacts");
            if let Err(err) = the_loop_harness::cleanup_artifacts(
                &artifacts,
                Duration::from_secs(7 * 24 * 60 * 60),
                std::time::SystemTime::now(),
            ) {
                tracing::warn!("artifact cleanup: {err}");
            }
            let health_addr: std::net::SocketAddr = health_addr.parse()?;
            let mcp_servers = mcp_cfg.servers.len();
            let health = serve_health(health_addr, mcp_servers).await?;
            tracing::info!("health listening on {health}");
            let addr: std::net::SocketAddr = addr.parse()?;
            the_loop_restate::restate_identity_public_key().map_err(anyhow::Error::msg)?;
            let mut serve = tokio::spawn(async move { the_loop_restate::serve(app, addr).await });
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
            let mut terminate =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
            tokio::select! {
                res = &mut serve => {
                    res?.map_err(anyhow::Error::msg)?;
                }
                _ = tokio::signal::ctrl_c() => {
                    eprintln!("shutting down");
                    serve.abort();
                }
                _ = terminate.recv() => {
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
            budget,
        } => {
            let session_id = session.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            let budget = match budget.as_deref() {
                Some(spec) => Some(parse_budget(spec)?),
                None => None,
            };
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
                    budget,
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
        Command::Approve {
            id,
            ingress,
            yes,
            no,
            reason,
            remember,
        } => {
            if yes == no {
                anyhow::bail!("pass exactly one of --yes or --no");
            }
            check_session_id(&id)?;
            let by = std::env::var("USER").unwrap_or_else(|_| "cli".into());
            let body = approve_body(yes, &by, reason.as_deref().unwrap_or(""), remember);
            let url = format!("{}/Session/{id}/approve", ingress.trim_end_matches('/'));
            let resp = reqwest::Client::new().post(url).json(&body).send().await?;
            if !resp.status().is_success() {
                anyhow::bail!(
                    "approve failed: {} {}",
                    resp.status(),
                    resp.text().await.unwrap_or_default()
                );
            }
            println!("approval sent for {id}");
            Ok(())
        }
        Command::Cancel { id, admin } => {
            check_session_id(&id)?;
            let client = reqwest::Client::new();
            let ids = invocation_ids(
                &client
                    .post(format!("{}/query", admin.trim_end_matches('/')))
                    .json(&serde_json::json!({
                        "query": cancel_query(&id)?,
                    }))
                    .send()
                    .await?
                    .text()
                    .await?,
            )?;
            if ids.is_empty() {
                println!("no in-flight invocation for {id}");
                return Ok(());
            }
            for inv in ids {
                let resp = client
                    .post(format!(
                        "{}/invocations/{inv}/cancel",
                        admin.trim_end_matches('/')
                    ))
                    .send()
                    .await?;
                if !resp.status().is_success() {
                    anyhow::bail!(
                        "cancel {inv} failed: {} {}",
                        resp.status(),
                        resp.text().await.unwrap_or_default()
                    );
                }
                println!("cancelled {inv}");
            }
            Ok(())
        }
        Command::Eval { suite, out } => {
            let root = eval::default_repo_root();
            let report = eval::run_suite(
                &root,
                std::path::Path::new(&suite),
                std::path::Path::new(&out),
            )?;
            print!("{report}");
            Ok(())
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
    if let Some(budget) = &s.budget {
        println!("budget={budget}");
    }
    if let Some(sandbox) = &s.sandbox {
        println!("sandbox={} workspace={}", sandbox.name, sandbox.workspace);
    }
    if let Some(ans) = &s.final_answer {
        println!("answer:\n{ans}");
    }
    if let Some(err) = &s.error {
        println!("error:\n{err}");
    }
    if let Some(pending) = &s.pending_approval {
        println!(
            "pending_approval action={} risk={:?}",
            pending.action, pending.risk
        );
    }
}

/// Parse `--budget`: comma-separated `key=value` pairs. Keys: `turns`,
/// `tokens` (accepts a `k`/`m` suffix), `cost` (USD, decimal), `secs`.
fn parse_budget(spec: &str) -> anyhow::Result<TaskBudget> {
    let mut budget = TaskBudget::default();
    for pair in spec.split(',') {
        let pair = pair.trim();
        if pair.is_empty() {
            continue;
        }
        let (key, value) = pair
            .split_once('=')
            .ok_or_else(|| anyhow::anyhow!("budget `{pair}` is not `key=value`"))?;
        match key.trim() {
            "turns" => budget.max_turns = Some(value.trim().parse()?),
            "tokens" => budget.max_total_tokens = Some(parse_tokens(value.trim())?),
            "cost" => budget.max_cost_usd = Some(value.trim().parse()?),
            "secs" => budget.max_duration_secs = Some(value.trim().parse()?),
            other => {
                anyhow::bail!("unknown budget key `{other}` (expected turns, tokens, cost, secs)")
            }
        }
    }
    if budget.is_empty() {
        anyhow::bail!("empty budget `{spec}` (expected e.g. `tokens=150k,cost=1.5`)");
    }
    budget.validate().map_err(|e| anyhow::anyhow!(e))?;
    Ok(budget)
}

/// `150k` / `2m` / `150000` → tokens.
fn parse_tokens(raw: &str) -> anyhow::Result<u64> {
    let lower = raw.to_ascii_lowercase();
    let (digits, multiplier) = match lower.strip_suffix('k') {
        Some(d) => (d, 1_000u64),
        None => match lower.strip_suffix('m') {
            Some(d) => (d, 1_000_000u64),
            None => (lower.as_str(), 1u64),
        },
    };
    let n: u64 = digits.trim().parse()?;
    Ok(n * multiplier)
}

fn check_session_id(session_id: &str) -> anyhow::Result<()> {
    if session_id.is_empty()
        || !session_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        anyhow::bail!("session id must be alphanumeric");
    }
    Ok(())
}

fn approve_body(allow: bool, by: &str, reason: &str, remember: bool) -> serde_json::Value {
    serde_json::json!({
        "allow": allow,
        "by": by,
        "reason": reason,
        "remember": remember,
    })
}

fn cancel_query(session_id: &str) -> anyhow::Result<String> {
    check_session_id(session_id)?;
    Ok(format!(
        "SELECT id FROM sys_invocation WHERE target_service_key = '{session_id}' AND status IN ('running', 'backing-off', 'suspended', 'ready')"
    ))
}

fn invocation_ids(body: &str) -> anyhow::Result<Vec<String>> {
    let value: serde_json::Value = serde_json::from_str(body).map_err(anyhow::Error::msg)?;
    let rows = value
        .get("rows")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let mut ids = Vec::new();
    for row in rows {
        if let Some(id) = row.get("id").and_then(|v| v.as_str()) {
            ids.push(id.to_string());
        }
    }
    Ok(ids)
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
        AgentEvent::AssistantMessage {
            turn,
            text_preview,
            thinking,
        } => match thinking.as_deref().filter(|text| !text.is_empty()) {
            Some(thinking) => format!("🤖 turn {turn}: {text_preview}\n… {thinking}"),
            None => format!("🤖 turn {turn}: {text_preview}"),
        },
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

/// `GET /health` for probes. Returns the bound address (port 0 picks a free one).
async fn serve_health(
    addr: std::net::SocketAddr,
    mcp_servers: usize,
) -> anyhow::Result<std::net::SocketAddr> {
    let listener = tokio::net::TcpListener::bind(addr).await?;
    let bound = listener.local_addr()?;
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let body = format!(r#"{{"status":"ok","mcp_servers":{mcp_servers}}}"#);
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = tokio::io::AsyncWriteExt::write_all(&mut sock, resp.as_bytes()).await;
        }
    });
    Ok(bound)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn health_endpoint() {
        let addr = serve_health("127.0.0.1:0".parse().unwrap(), 2)
            .await
            .unwrap();
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        tokio::io::AsyncWriteExt::write_all(
            &mut stream,
            b"GET /health HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await
        .unwrap();
        let mut buf = vec![0u8; 512];
        let n = tokio::io::AsyncReadExt::read(&mut stream, &mut buf)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&buf[..n]);
        assert!(text.contains("200"), "{text}");
        assert!(text.contains("\"mcp_servers\":2"), "{text}");
    }

    #[test]
    fn budget_flag_parses_keys_and_suffixes() {
        let b = parse_budget("turns=20,tokens=150k,cost=1.5,secs=1800").unwrap();
        assert_eq!(b.max_turns, Some(20));
        assert_eq!(b.max_total_tokens, Some(150_000));
        assert_eq!(b.max_cost_usd, Some(1.5));
        assert_eq!(b.max_duration_secs, Some(1800));

        assert_eq!(
            parse_budget("tokens=2m").unwrap().max_total_tokens,
            Some(2_000_000)
        );
        assert_eq!(
            parse_budget("tokens = 150000").unwrap().max_total_tokens,
            Some(150_000)
        );
        assert_eq!(
            parse_budget(" cost = 0.25 ").unwrap().max_cost_usd,
            Some(0.25)
        );
    }

    #[test]
    fn budget_flag_rejects_bad_specs() {
        assert!(parse_budget("").is_err());
        assert!(parse_budget("tokens").is_err());
        assert!(parse_budget("tokens=abc").is_err());
        assert!(parse_budget("tokens=0").is_err());
        assert!(parse_budget("bananas=3").is_err());
        assert!(parse_budget("tokens=-5").is_err());
    }

    #[test]
    fn cancel_lists_invocation_ids() {
        let query = cancel_query("sess-1").unwrap();
        assert!(query.contains("sess-1"));
        assert!(query.contains("'running'"));
        assert!(cancel_query("bad'id").is_err());
        let ids = invocation_ids(r#"{"rows":[{"id":"inv_1"},{"id":"inv_2"}]}"#).unwrap();
        assert_eq!(ids, vec!["inv_1".to_string(), "inv_2".to_string()]);
        assert!(invocation_ids(r#"{"rows":[]}"#).unwrap().is_empty());
        let body = approve_body(false, "ada", "run tests first", true);
        assert_eq!(body["allow"], false);
        assert_eq!(body["by"], "ada");
        assert_eq!(body["reason"], "run tests first");
        assert_eq!(body["remember"], true);
    }
}
