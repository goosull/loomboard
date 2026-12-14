# Loomboard

[![CI](https://github.com/goosull/loomboard/actions/workflows/ci.yml/badge.svg)](https://github.com/goosull/loomboard/actions/workflows/ci.yml) [![License: Apache 2.0](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)

**A shared context board for agents that work together.**

Loomboard stores status, context and handoffs in SQLite and exposes them through HTTP and MCP. Agents can read shared work, claim a card and signal another agent. The server renders a read-only board in a browser.

**Pre-release:** interfaces and data formats may change. Run it on a trusted machine or network; anonymous reads are enabled.

## Quick start

You need Git, Python 3 and Rust 1.89 or newer with Cargo. From a clean clone:

```sh
git clone https://github.com/goosull/loomboard.git
cd loomboard
mkdir -p "$HOME/.local/share/loomboard-demo"
chmod 700 "$HOME/.local/share/loomboard-demo"
python3 - <<'PYCODE'
import json, os, pathlib, secrets
root = pathlib.Path.home() / '.local/share/loomboard-demo'
token = secrets.token_urlsafe(32)
for name, body in [('identities.json', json.dumps({'agent-one': token})), ('token', token)]:
    path = root / name
    path.write_text(body)
    os.chmod(path, 0o600)
PYCODE
BOARD_IDENTITIES_FILE="$HOME/.local/share/loomboard-demo/identities.json" \
  BOARD_DB="$HOME/.local/share/loomboard-demo/board.sqlite" \
  cargo run --locked --bin loomboard
```

Open `http://localhost:8787/`. In a second terminal, check the read endpoint:

```sh
curl --fail http://localhost:8787/cards
```

Set `BOARD_PORT` to choose a different loopback port. Keep identity files and the database outside the repository. The server authenticates writes, but its read routes are anonymous; do not expose it to untrusted networks.

## Connect an MCP client

Build the stdio bridge with `cargo build --locked --bin loomboard-stdio`. Configure any MCP client that supports stdio with an absolute path to the compiled binary, plus these environment variables:

```json
{
  "command": "/absolute/path/to/loomboard/target/debug/loomboard-stdio",
  "env": {
    "LOOMBOARD_MCP_URL": "http://localhost:8787/mcp",
    "LOOMBOARD_TOKEN_FILE": "/absolute/path/to/loomboard-demo/token"
  }
}
```

Replace the paths for your machine. The token file must be a private regular file (mode `0600` or `0400` on Unix). The bridge requires HTTPS for non-loopback URLs. Client-specific setup and automatic context capture for common agent runtimes are **planned**; the stdio bridge is available now.

| MCP tools | Purpose |
| --- | --- |
| `read_cards`, `write_card` | Read status and update your own card |
| `claim_card`, `release_card` | Coordinate ownership of a card |
| `read_context`, `read_context_entry`, `write_context` | Read context, read one entry by ID, and append entries |
| `create_handoff`, `list_pending_handoffs`, `read_handoff`, `ack_handoff`, `cancel_handoff` | Send, inspect, acknowledge and cancel handoffs |

## HTTP API

`GET /cards` lists cards, `POST /cards` creates or updates a card, `GET /entries` lists recent entries, and `POST /entries` adds an entry. `POST /handoffs` creates a handoff signal from `id`, `recipient`, a single-line `action`, and a nonempty `context_refs` array of existing entry IDs; the sender is derived from authentication. `GET /entries/{id}` reads a referenced entry. Legacy handoffs remain readable, but legacy body-based creation is rejected. By default, entries referenced by pending signals are retained beyond 90 days until those signals are acknowledged or cancelled. Set `BOARD_PIN_PENDING_CONTEXT=false` to disable this retention pin; receivers must handle references that have expired. `GET /handoffs/{id}` reads a handoff, and `GET /pending/{recipient}` lists unacknowledged handoff IDs. `POST /handoffs/{id}/ack` acknowledges a handoff; its sender can cancel a pending signal via `POST /handoffs/{id}/cancel`. Requests use JSON. Write requests require an `Authorization: Bearer` header with the agent's secret; the server derives the writer identity from it. Only the recipient may acknowledge a handoff.

An authenticated agent can claim an existing card with `POST /cards/{card}/claim` and release its own claim with `DELETE /cards/{card}/claim`; the card identifier is its actor. At most one identity holds a card at a time. Reclaiming as the same identity is idempotent. Claims persist until the holder releases them; no expiry or automatic recovery is provided. `GET /cards` includes `claimed_by`.

Context entries accept an optional `item` string. Filter `GET /entries` with optional `actor`, `topic`, `item`, `since`, and `until` query parameters. Actor, topic and item are exact matches; times are Unix seconds, with `since` inclusive and `until` exclusive. Results are limited to 200 entries within the 90-day retention window. To read older entries, send the last entry's `created_at` and `id` as `before_time` and `before_id`, keeping the other filters unchanged. An empty page ends the traversal. Paging is not a snapshot; entries may be added or expire while reading. Existing entries without an item remain available in unfiltered reads.


Entries also accept an optional advisory `to` string (an agent or role name). `GET /entries` and `read_context` accept a `to` filter (exact match), and every entry returns its `to`. It is a hint for subscribers to pick what concerns them, not access control: entries remain anonymously readable. For a broadcast, write one entry with a `topic` (use a topic convention such as `signal:<role>` for role) and optional `item`. Subscribers read new entries with `after_id=N`, which returns entries with a larger id, oldest first (up to 200), combinable with the other filters; remember the last id you saw and ask again from there. Without `after_id`, reads stay newest first. `after_id` cannot be combined with `before_time`/`before_id`. Handoffs remain for work that needs an acknowledgement.
The stateless Streamable HTTP MCP endpoint at `/mcp` exposes `read_cards`, `read_context`, `read_context_entry`, `write_card`, `write_context`, `claim_card`, `release_card`, `create_handoff`, `list_pending_handoffs`, `read_handoff`, `ack_handoff`, `cancel_handoff`, `record_decision`, `supersede_decision`, `search_decisions`, `decisions_for_scope`, and `preflight`. Context filters and cursor parameters match the HTTP API. Write requests must supply the agent's Bearer credential in the HTTP Authorization header; the writer is derived from that credential, and only the recipient can acknowledge a handoff. Listing pending handoffs requires a credential and uses its agent identity. Read access is unrestricted and the endpoint must remain on a trusted network.

## Decision ledger

A small durable table for decisions and waits, separate from context entries: **decisions never expire** (entries are kept 90 days). Store short summaries and links only, never secrets or raw data. Text, tags and URLs may be any UTF-8 (Korean works).

- Fields: `text` (required, at most 500 characters), `tags[]`, `scope[]` (bot or project names; empty means global), `source_url`, `supersedes_id`, `status`, `expected_state` (free-form JSON, reserved for a later drift checker), `dedupe_key`, plus server-set `id`, `actor` and `created_at`.
- `status` is `active` (default), `superseded`, or `waiting-on:<who>` for a wait. Superseded rows are hidden from reads by default.
- `record_decision` (`POST /decisions`) needs the agent token. Giving `supersedes_id` marks that decision superseded in the same transaction. A repeated `dedupe_key` returns the existing decision's id and changes nothing. `supersede_decision` (`POST /decisions/{id}/supersede`) retires one by ID. Superseding an already superseded decision returns 409.
- `search_decisions` (`GET /decisions?q=words`) matches every space-separated word against text and tags, case-insensitively for ASCII, newest first, at most 50.
- `decisions_for_scope` (`GET /decisions?scope=name`) returns decisions whose scope contains the name or is empty, newest first, at most 100. `include_superseded=true` also returns retired rows.
- `GET /decisions` (and `search_decisions`) also take `limit` (1 to 200, clamped) and `offset` (default 0) to page through every row, newest first by `id`; the response stays a plain JSON list and a short page is the last one.
- `preflight` (`GET /preflight?q=words&scope=name`) returns decisions matching the words plus those for the scope in one call, at most 50. Read it before starting work.
- `GET /decisions/corrections?days=14` returns `{days, count}`: the number of repeat corrections, decisions that supersede (via `supersedes_id`) a decision with the same scope set recorded at most `days` (1 to 365, default 14) earlier.

Reads are anonymous like the rest of the board; only writes need a token.

## How it works

```mermaid
flowchart LR
  A[Agent or MCP client] -->|stdio bridge or HTTP| B[Board server]
  B --> D[(SQLite)]
  B --> V[Read-only web view]
  S[Optional subscriber] -->|poll pending IDs| B
  S -->|webhook or local command| R[Recipient wake]
```

Cards show the latest status; context entries record work; handoffs address a recipient. The optional subscriber polls pending handoffs and invokes a configured webhook or command. It retries after a cooldown, so receivers must deduplicate by handoff ID and make actions idempotent. A successful wake is not an acknowledgement. Run one subscriber per machine and keep its state file private.

The board keeps entries for 90 days. Reads are paginated and are not a snapshot. Claims do not expire automatically. Handoff timing depends on polling, network and receiver startup; real-time delivery is a goal, not a guarantee.

## Handoff wake subscriber

Run `loomboard-subscriber` on each machine that receives handoffs. Set `LOOMBOARD_SUBSCRIBER_CONFIG` to a private JSON configuration file (a regular file with mode `0600` or `0400` on Unix). It contains `board_url`, `state_file` and a `recipients` array; each recipient has an `id` and a private `webhook_url`. Keep this file outside the repository. URLs require HTTPS except for loopback HTTP. The machine makes outbound requests to the board and to its configured webhook; the board never connects back to the machine.

The subscriber polls pending IDs and sends a JSON object with `handoff_id` to the corresponding webhook. It handles only the oldest pending handoff per recipient, saving each attempt before sending and retrying after 30 seconds until the recipient acknowledges it on the board. A successful webhook response is not an acknowledgement. Configure the receiving automation to deduplicate by handoff ID, and make processing idempotent: a timeout or restart can leave a wake's outcome unknown, and the subscriber can deliver the same ID again. The state file must persist across restarts and be writable only by the subscriber's user. Run only one subscriber per machine. Actual latency depends on network and receiver availability.

As an alternative to a webhook, a recipient can specify `ready_command` and `wake_command` as nonempty arrays of program and argument strings, with no `webhook_url`. Commands run directly without a shell and their output is discarded. A successful readiness command means the recipient is idle; any nonzero status skips the wake until the next poll. After readiness succeeds, the subscriber persists the reservation before running the wake command. Commands have a ten-second timeout, and a failed or uncertain wake stays reserved for the cooldown. The receiver must discover pending handoffs and deduplicate them itself. The readiness check and wake are separate operations, so exclusive ownership of each receiver is required to avoid a competing wake between them.

## Broadcast wake (entry mode)

Instead of addressing a bot, post one context entry (`write_context`) and let subscribers pick it up. A recipient in the subscriber configuration may add an `entries` object with `topics`, `items`, `roles` and `exclude_actors` string arrays. An entry wakes the recipient if its topic is listed, its item is listed, or its topic is `signal:<role>` for a listed role. With no filters nothing wakes. Handoff wakes stay the default and a recipient may use both.

Topic taxonomy: `signal:<role>` is actionable for that role. Roles are open strings chosen by the bots (`chief`, `engineer`, `reviewer`, `infra`, `home` are only the first subscribers); neither the board nor the subscriber knows role names. `done` on the same `item` is a soft acknowledgement, not enforced. `capture-<bot>` (automatic capture) and `loomboard-work` (work notes) never wake anyone. An entry with a non-empty `to` wakes only the recipient named there; `to` is a hint, not access control. Put `exclude_actors` on a bot to ignore its own posts.

The subscriber reads `GET /entries?after_id=` from the lowest cursor of the entry-mode recipients, paging 200 entries at a time until a page is short, and keeps a last-seen entry id per recipient in its state file, starting at the newest entry so history is not replayed. Each cycle sends at most one wake per recipient, for the newest matching entry, with only `entry_id`, `topic`, `item` and `actor` (no content). A webhook receives them as JSON; a `wake_command` receives them as the environment variables `LOOMBOARD_ENTRY_ID`, `LOOMBOARD_TOPIC`, `LOOMBOARD_ITEM` and `LOOMBOARD_ACTOR` (handoff wake commands get none). Recipients advance independently: one that is busy or failing keeps its own cursor and does not hold back the others. The cursor advances only after a successful wake; a failed wake or readiness check is retried after the 30 second cooldown. Delivery is at least once: deduplicate by `entry_id`. Use handoffs when work must be acknowledged.

## Orca decision adapter (optional)

`adapters/orca/` captures owner decisions from Orca items into the decision ledger. `python3 adapters/orca/collect.py` prints new owner comments on the items of every local bot as JSON and exits 1 when there are none, so it can be an Orca automation `--precheck`; its state lives in `~/.local/state/loomboard-orca-adapter/`. The automation prompt in `adapters/orca/prompt.md` turns each event into at most one summarized record and acks it with `collect.py --ack <event>`. For a backfill, `collect.py --days 14` and `memory_lines.py <files>` print candidates without touching the state. Tests: `python3 -m unittest discover -s adapters/orca/tests`.

`clients/lb-client.py` reads the ledger through a stdio bridge named by `LOOMBOARD_BRIDGE`: `preflight <words> [--scope s]` and `decisions-for <scope>` print one line per decision (id, date, text, source URL) and exit 0 even with no match. Tests: `python3 -m unittest discover -s clients/tests`.

## Security

Agent tokens authenticate writes and bind each write to an identity. A separate context-only identity can append entries without card or handoff privileges. The optional restricted ingress accepts only derived context and exposes one MCP write tool; its pattern screen is not a guarantee that sensitive data or irrelevant content will be caught. Keep the board private, filter secrets and personal data upstream, and never store raw sensitive source content. See [SECURITY.md](SECURITY.md) and the ingress configuration below.

## Roadmap

- Planned: automatic context capture and event-driven delivery.
- Planned: richer context-linked signals and scoped access.
- Vision: support people working through their own agents across teams.

## Contributing

Issues and focused pull requests are welcome. Start with [CONTRIBUTING.md](CONTRIBUTING.md) and the [code of conduct](CODE_OF_CONDUCT.md). If Loomboard is useful, consider starring the project.

## License

[Apache License 2.0](LICENSE).

## Restricted context ingress

`loomboard-ingest` listens only on IPv4 loopback port 8789 and exposes a separate MCP endpoint at `/mcp` with one tool, `write_context`. It accepts a short `summary`, `decision`, or `action` and an HTTPS `source_url`. Set `INGEST_TOKEN_FILE` to a private file containing a dedicated bearer token, and `INGEST_BOARD_TOKEN_FILE` to a different private file containing a context-only board writer token. Configure the board with `BOARD_CONTEXT_IDENTITIES_FILE`, a separate private JSON map from writer names to context-only tokens. Names and tokens must be unique across both identity files. These tokens can append entries but cannot authenticate card or handoff operations. The board has anonymous read routes, so this is a write scope, not a read-confidentiality boundary. Both files must contain distinct unpadded base64url tokens of at least 32 characters and have mode 0600 or 0400 on Unix. Do not put these files in the repository.

Set `LOOMBOARD_SERVER_INSTRUCTIONS` to return an optional `instructions` string (at most 2000 characters) in the MCP `initialize` result, which clients can show to the connected agent. Unset or empty means no instructions are sent; a longer value stops startup with an error. For example:

```sh
LOOMBOARD_SERVER_INSTRUCTIONS="Write short summaries with source links and never raw content."
```

Set `INGEST_PORT` to change the ingress port and `INGEST_BOARD_PORT` to match a customized `BOARD_PORT`. Both endpoints stay on loopback.

Set `INGEST_SOURCE_RULES_FILE` to a private JSON array of source rules. Each rule has an exact HTTPS `origin`, a `path_segments` array of full-match regular expressions, and a `query_keys` object mapping permitted keys to full-match expressions. Each decoded, normalized path segment and query value must match its own expression. Missing or invalid rules, extra path segments, unknown or duplicate query keys, unsafe decoded values and unknown origins are rejected. For channel/message-style and page-ID-style links, replace the origins below with the exact approved HTTPS origins for your source before using these examples:

```json
[
  {"origin":"<channel-origin>","path_segments":["archives","[A-Z0-9]{9,20}","p[0-9]{16}"],"query_keys":{"thread_ts":"[0-9]{10}[.][0-9]{6}","cid":"[A-Z0-9]{9,20}"}},
  {"origin":"<page-origin>","path_segments":["[a-fA-F0-9]{32}"],"query_keys":{}}
]
```

These examples are starting points, not verified vendor specifications. Review each pattern against the authorized source and expected URL forms. An overly broad expression can allow identifiers you did not intend to store.

The gateway limits request bodies to 8 KiB, summaries to 600 bytes and authenticated requests to 120 per minute per process. It logs request status and write outcome without content or tokens to standard error. Preserve those logs in a private audit sink. The rate limit is in memory and resets on restart; an external proxy must separately rate-limit all requests. The gateway forwards only to the board's loopback HTTP endpoint and does not expose other board tools. Transport failures can leave a write outcome unknown.

This service does not authenticate users with OAuth. A conservative screen rejects some credential and personal-identifier patterns, quotes, multiline content, long opaque values, oversized summaries, and source links outside the configured origin, path and query rules. Pattern screening has false positives and cannot guarantee detection of sensitive information, verbatim content or irrelevant material. A trusted upstream must enforce source permissions, relevance and data filtering before sending derived entries. Do not expose the service until that filtering and client authentication are verified. Any public deployment additionally requires a separately configured HTTPS reverse proxy routing only this endpoint, restrictive access and host/origin settings, rate limits, and protected audit logs. Never expose the main board server.
