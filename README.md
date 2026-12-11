# support-agent

The worker that answers Polyfrost support tickets. It listens to plus-backend's agent event stream, runs a turn on each ticket that needs one, and talks to the backend only through its MCP server. Models come from the Claude API.

## Build

Needs Rust 1.98 or newer. It builds on Windows and Linux.

```
cargo build --release
```

## Run

Set these, then start `target/release/support-agent`.

| Variable | Required | What it is |
|---|---|---|
| `SUPPORT_AGENT_BACKEND_URL` | yes | plus-backend's base URL, for example `https://api.polyfrost.org` |
| `SUPPORT_AGENT_TOKEN` | yes | An API token with the `support_agent` scope |
| `SUPPORT_AGENT_KEYS` | yes | Claude API keys as `key_ref=key` pairs separated by commas. The backend picks the `key_ref` for each turn |
| `SUPPORT_AGENT_ANTHROPIC_URL` | no | Defaults to `https://api.anthropic.com` |
| `SUPPORT_AGENT_CONCURRENCY` | no | Turns running at once. Defaults to 4 |
| `SUPPORT_AGENT_PERSONAS` | no | Path to a JSON file mapping persona names to a style line |
| `SUPPORT_AGENT_LINK_APPROVAL_TIMEOUT` | no | Link approval wait used in the prompt when the backend doesn't send one with the turn. Defaults to `10 minutes` |
| `SUPPORT_AGENT_OPUS_EFFORT` | no | `low`, `medium`, `high`, `xhigh` or `max`. Defaults to `high` |
| `SUPPORT_AGENT_KEEPALIVE` | no | `off` stops the prompt cache refreshes |
| `SUPPORT_AGENT_WORK_POLL_SECS` | no | How often to check for missed work. Defaults to 300, minimum 30 |
| `SUPPORT_AGENT_SHUTDOWN_GRACE_SECS` | no | How long running turns get to finish on shutdown. Defaults to 60 |
| `SUPPORT_AGENT_TICKETS` | no | Ticket ids separated by commas. When set, the agent works only on these tickets and ignores the rest. Meant for test servers |
| `SUPPORT_AGENT_LOG` | no | Log filter, for example `support_agent=debug,info`. Defaults to `info` |

Keys and the token are never logged. Keep them in your service manager's secret store, not in a file next to the binary.

A personas file looks like this:

```json
{
	"Frost": "Friendly and brief. Uses the player's name once."
}
```

## Stopping

Ctrl+C, SIGTERM on Linux or Ctrl+Break on Windows. Running turns get the grace period to finish. Turns still running after that are dropped, and the backend frees their locks when they expire.

## What a turn does

1. Starts the turn on the backend, which checks the quiet window, caps and pacing.
2. Short follow-ups ("thanks", "ok") get a cheap ACK/RUN check on Haiku, and the turn ends there when nothing needs an answer.
3. A first message that fits a canned reply gets a Haiku macro pick.
4. New logs and crash reports are read by Haiku into a short digest. The backend screens each digest before Sonnet sees it.
5. Sonnet works the ticket with the agent tools, and can move the turn to Opus when it's stuck. A turn sends at most one reply.
6. Usage and cost go back to the backend after every model call.

When a key's organization runs out of credit, the turn tells the backend and retries once on the next key.

## Missing backend tools

Some agent tools aren't on the backend yet. The process lists them at startup and shutdown, and the model gets "not available yet" when it calls one.
