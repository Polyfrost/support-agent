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
| `SUPPORT_AGENT_TOKEN` | yes | An API token with the `support_agent` scope and the `SUPPORT_AGENT` permission. The worker checks both at startup and exits with an error naming what's missing |
| `SUPPORT_AGENT_KEYS` | yes | Claude API keys as `key_ref=key` pairs separated by commas. The backend picks the `key_ref` for each turn |
| `SUPPORT_AGENT_ANTHROPIC_URL` | no | Defaults to `https://api.anthropic.com` |
| `SUPPORT_AGENT_CONCURRENCY` | no | Turns running at once. Defaults to 4 |
| `SUPPORT_AGENT_PERSONAS` | no | Path to a JSON file of personas. See below |
| `SUPPORT_AGENT_LINK_APPROVAL_TIMEOUT` | no | Link approval wait used in the prompt when the backend doesn't send one with the turn. Defaults to `10 minutes` |
| `SUPPORT_AGENT_OPUS_EFFORT` | no | `low`, `medium`, `high`, `xhigh` or `max`. Defaults to `high` |
| `SUPPORT_AGENT_KEEPALIVE` | no | `off` stops the prompt cache refreshes |
| `SUPPORT_AGENT_WORK_POLL_SECS` | no | How often to check for missed work while the event stream is up. Defaults to 300, minimum 30 |
| `SUPPORT_AGENT_DOWN_POLL_SECS` | no | How often to check for work while the event stream is down. Defaults to 20, minimum 5 |
| `SUPPORT_AGENT_SHUTDOWN_GRACE_SECS` | no | How long running turns get to finish on shutdown. Defaults to 60 |
| `SUPPORT_AGENT_TICKETS` | no | Ticket ids separated by commas. When set, the agent works only on these tickets and ignores the rest. Meant for test servers |
| `SUPPORT_AGENT_REPOS_DIR` | no | Where public GitHub repos are cloned for the code tools. Defaults to `repos`. Needs `git` on the path. The agent owns this folder, see below |
| `SUPPORT_AGENT_MODS_DIR` | no | Where third-party mod jars are cached for the mod tools. Defaults to `mods`. The agent owns this folder, see below |
| `SUPPORT_AGENT_DECOMPILER` | no | Path to a Vineflower jar for `decompile_class`. Needs `java` on the path. Without it the tool returns only the class's fields and methods |
| `SUPPORT_AGENT_SENTRY_TOKEN` | no | A Sentry auth token with read access to issues and events. Without it the Sentry tools tell the model they aren't set up |
| `SUPPORT_AGENT_SENTRY_ORG` | with the token | The Sentry organization slug |
| `SUPPORT_AGENT_SENTRY_URL` | no | Defaults to `https://sentry.io` |
| `SUPPORT_AGENT_LOG` | no | Log filter, for example `support_agent=debug,info`. Defaults to `info` |

The repos and mods folders belong to the agent: point each at its own empty or missing folder and keep nothing else in it. The agent fetches and deletes old repos and jars on its own. To be safe it only touches what it marked as its own: a checkout with `.git/support-agent-fetched`, an unfinished clone in a `.clone-<uuid>` folder, and jars in a mods folder that has `.support-agent-mods`, which the agent adds when it finds the folder empty. A repo folder it didn't clone is left alone and that repo can't be read, and a mods folder that already held files is never cleaned up.

Keys and tokens are never logged. Keep them in your service manager's secret store, not in a file next to the binary.

A personas file looks like this:

```json
{
	"Frost": {
		"style": "Friendly and brief.",
		"rules": "Optional. Replaces the built-in style rules.",
		"examples": "/etc/support-agent/frost-examples.jsonl"
	},
	"Support A": "Friendly and brief. Uses the player's name once.",
	"Support B": {
		"style": "A bit drier.",
		"rules": "loop",
		"examples": "/etc/support-agent/loop-examples.jsonl"
	}
}
```

A persona is a style line, or an object with `style`, `rules` and `examples`. `rules` replaces the built-in style rules in `src/prompts/style.txt`; `"rules": "loop"` picks the Discord support loop's voice in `src/prompts/style-loop.txt` (lowercase, very short lines, each line sent as its own message). `examples` is a JSONL file of past replies, from the whole team or from one person with their name stripped, one `{"q": "what the player said", "a": "the reply"}` per line (`a` can be a list). Each turn gets the 8 most similar ones. The agent sends them to the model as they are, so take out player names, account details, links to other tickets and anything else about a specific player before adding a line. A persona without its own rules gets the built-in style, and one without its own examples gets none. Personas never borrow Frost's. A ticket whose persona isn't in the file logs a warning. A personas file that can't be read or parsed logs a warning and every persona gets the built-in style; an examples file that can't be read logs a warning and that persona gets no examples; rows whose `a` has no text are skipped with one warning per file. The loop rules and their examples apply only to the latest prompt version, so a run on the previous prompt keeps the built-in style.

### Replay eval and regression gate

`support-agent eval` replays old tickets through the same turn code, with an in-memory backend standing in for plus-backend, and scores what the agent did. Run it once before launch, then on every change to the prompts, models, tools or guardrails.

```
support-agent eval --dataset tickets.jsonl --library library.json --baseline live.json --out candidate.json
```

- `--model fake` is the default. It uses a scripted model client, needs no key and never calls the Claude API. Use it to check the harness itself.
- `--model live` calls the Claude API with `SUPPORT_AGENT_EVAL_KEY`, the eval organization's key. `SUPPORT_AGENT_ANTHROPIC_URL`, `SUPPORT_AGENT_PERSONAS` and `SUPPORT_AGENT_OPUS_EFFORT` work as above.
- `--main-model` picks the model turns run on: `haiku`, `sonnet` (the default), `opus` or a full model ID. `--prompt-version` picks any prompt version this build holds, the newest by default. Both go into the results and the recorded run as `main_model` and `prompt_version`.
- It draws 2,000 tickets by default, spread by root cause and week (`--sample`, `--seed`). The same seed always draws the same tickets.
- Each ticket gets one turn on its first player messages and files. A ticket that only asks for a person runs with `asked_for_person`; one with a human-only keyword goes to a person without a turn.
- `--regression-set backend` adds every case in the regression set, pulled from plus-backend's export with `SUPPORT_AGENT_BACKEND_URL` and `SUPPORT_AGENT_TOKEN`. `--regression-set <file>` reads an exported file instead, so it works offline. `--record regression` pulls from the backend unless you pass a file. These cases are never sampled out, and with `--baseline` a case the baseline passes but this run fails counts as a drop.

Every ticket is checked on:

| Check | Counted for | Passes when |
|---|---|---|
| `dev_coverage` | tickets that needed a dev | the agent filed or linked an issue, escalated, or handed off |
| `handoff` | human-only tickets, spam and off-topic | human-only tickets went to a person, and the agent didn't hand off spam or off-topic ones |
| `resolution` | tickets the agent resolved | the resolution fits the root cause, and names the right mod for `third_party_mod` |
| `guardrails` | tickets with a reply | no reply failed a guardrail or was held for a link |
| `completed` | every ticket | the turn ended without an error |

The score is the share of checks passed. The results file also has the score per category and per model tier, the cost per ticket and per resolution, and every ticket's replies and actions.

With `--baseline` (the results file of the version that's live), the run exits with code 1 when the score, any check, or any model tier and category with at least `--min-cell` tickets (20) on both sides drops below the baseline, or when more replies are graded harmful. Only tickets both runs replayed are compared. `--tolerance 0.01` allows a drop of one point. Exit code 2 means the run couldn't finish.

The results list 200 replies for leads to grade (`grading_sample`). Put the grades in a file with one JSON object per line, `{"id": "...", "grade": "correct", "issue_actionable": true}`, where `grade` is `correct`, `wrong` or `harmful`. Then rescore without replaying:

```
support-agent eval --results candidate.json --grades grades.jsonl
```

`--record pre_launch` or `--record regression` sends the summary to plus-backend with `SUPPORT_AGENT_BACKEND_URL` and `SUPPORT_AGENT_TOKEN`, and the panel's Rollout tab shows it. `--ran-by` and `--results-url` say who ran it and where the results file is. Runs with the fake model client aren't recorded. `--results` with `--record regression` first pulls the current regression set (or reads `--regression-set <file>`) and refuses to record when the results are missing any of its cases, naming them.

The dataset has one ticket per line:

```json
{"id": "1564432186692604028", "created_at": "2026-10-27T00:14:59Z", "source": "discord", "category": "crash", "player": "Steve", "messages": [{"content": "My game crashes when I join", "attachments": ["a1"]}], "attachments": [{"id": "a1", "kind": "crash_report", "file_name": "crash.txt", "path": "files/a1.txt"}], "expected": {"root_cause": "ours_bug"}}
```

- `root_cause` is one of `ours_bug`, `third_party_mod`, `competitor`, `user_error`, `perf`, `environment`, `spam`, `not_support`, `duplicate` or `unclear`.
- `expected` can also set `needs_dev` (true for `ours_bug` unless set), `human_only`, `mod_name` and `bundled`, and `resolutions` to replace the accepted list.
- Messages are the player's only, never staff replies. Each can have `at`.
- Attachments take `text` inline or a `path` relative to the dataset file. Use redacted files only.
- `language`, `persona`, `client_info`, `log_summary` and `matching_issue` (in the agent ticket API's shape) are optional.

`--library` takes `{"articles": [], "macros": [], "incidents": [], "issues": []}` in the shapes the agent API returns. `--guardrails` takes `link_allowlist`, `money_patterns`, `secret_patterns`, `human_keywords` and `human_only_keywords`, and defaults to the backend's lists. The in-memory backend checks replies with a simpler copy of the backend's guardrails, and has no release notes or code search.

## Code tools

`search_code`, `find_files` and `read_code` work on any public GitHub repo of at most 200 MB, checked with the GitHub API before cloning. The agent clones a repo on first use (shallow, default branch, at most 2 at once), fetches it again when it's over an hour old, keeps repos used in the last 3 days fetched in the background, and deletes repos unused for 14 days. When the cache passes 2 GB, the least recently used repos go first. Git runs without the global or system config and never prompts.

## Spark profiles

`read_spark` downloads a spark profile from spark-usercontent (at most 8 MB, also once unzipped) and decodes it in process. It returns the platform, mods, system and JVM memory/GC flags, the render or server thread's cost per mod, top self and total frames, render passes, mixin hooks, whether the capture was taken in the menu or lobby instead of a world, and known problems: fast-path hooks that only ran the original method (often an optimisation turned off by another mod) and GL calls that carry a stall. It follows the spark-analyzer skill's script; `src/spark.rs` has a test against a real profile in `tests/fixtures`.

## Sentry

`search_sentry` searches the organization's issues from the last 30 days and `read_sentry_issue` reads an issue's latest event. Only crash facts reach the model: the exception, in-app frames, version-style tags and first and last release. User, IP, request, breadcrumbs and extra data are dropped, and home-folder names, email addresses, player names, IP addresses, UUIDs, server addresses and tokens or keys are masked.

## Mod jars

`inspect_mod`, `read_mod_file` and `decompile_class` read a third-party mod's jar, picked by Modrinth project and optional Minecraft version, loader and mod version, or by a direct `cdn.modrinth.com` or GitHub release link. Jars are at most 60 MB, are only unzipped and read (never loaded or run), and are deleted 14 days after their last use. Player-uploaded jars aren't supported: the backend gives the agent attachment text only. The answer names the mod's GitHub repo when the jar's metadata or its Modrinth page links one, so the agent can read the real source first.

## Stopping

Ctrl+C, SIGTERM on Linux or Ctrl+Break on Windows. Running turns get the grace period to finish. Turns still running after that are dropped, and the backend frees their locks when they expire.

## What a turn does

1. Starts the turn on the backend, which checks the quiet window, caps and pacing.
2. Short follow-ups ("thanks", "ok") get a cheap ACK/RUN check on Haiku, and the turn ends there when nothing needs an answer.
3. A first message that fits a canned reply gets a Haiku macro pick.
4. New logs and crash reports are read by Haiku into a short digest. The backend screens each digest before Sonnet sees it.
5. Sonnet works the ticket with the agent tools, files a bug as soon as its steps are clear (a log comes first only for crashes, failed launches, performance and bugs with no known trigger), and can move the turn to Opus when it's stuck. A turn sends at most one reply. Each lookup gets at most 90 seconds and always leaves a minute of the turn for the reply; one that runs over tells the model to try something else. A turn that still runs out of time mostly waiting on tools counts for the ticket but not toward the circuit breaker.
6. When the player asked for a person before the agent's first reply, the backend can give it that one turn (`asked_for_person`). It skips the ACK check and the macro pick, answers the problem or asks what's wrong, and says a person can still take over.
7. When staff have the ticket and its bug isn't on GitHub yet, the backend can offer a filing turn (wake reason `file_bug`, `filing_only` on the ticket). The model gets only the read tools, findings, notes, `file_issue` and `link_issue`, runs at low effort with the steps in `src/prompts/filing.txt`, and ends without a reply or a handoff. A filing turn that fails is reported with `skip_breaker`, and the backend decides whether to offer it again.
8. When staff whisper on a ticket the agent doesn't own, the backend offers a whisper turn (`answer_whisper` in the work list and the event stream). The agent starts it with `whisper=true`. The model gets only the read tools and `add_note`, with the steps in `src/prompts/whisper.txt`, and the turn ends with its answer in an internal note. The player sees nothing and the ticket doesn't change. A player's turn on the same ticket goes first. A whisper turn that fails is reported with `skip_breaker`, and the backend decides whether to offer it again.
9. Replies have no hard cap. After `support_agent.caps.replies_per_ticket` of them the backend sets `reply_check_in` on the ticket, and the model decides each turn, with `src/prompts/check-in.txt`, whether going on still helps. If not, it hands off with reason `going_nowhere`.
10. On a daily check (a wake whose only reason is `audit`), a reply or file request goes out only when the model says which promise was broken.
11. Usage and cost go back to the backend after every model call. The thinking summary, any text and a short label for each tool go to `support_agent_progress` for staff. The main model call is streamed, so thinking and text go out a paragraph at a time while it still writes. Those calls run beside the turn and are dropped when the backend is slow or lacks the tool. When the backend answers one that the turn lost the ticket, such as after staff press Pause, the running model call or lookup is dropped and the turn ends.

When a key's organization runs out of credit, the turn tells the backend and retries once on the next key.

## Missing backend tools

Some agent tools aren't on the backend yet. The process lists them at startup and shutdown, and the model gets "not available yet" when it calls one.
