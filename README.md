# Loomboard

Loomboard is an experimental shared context board for people and software agents. It stores status cards, short context entries and handoffs in SQLite and offers an HTTP interface. It is under active development and is not ready for production use.

## Quick start

Install a current Rust toolchain and create a private JSON file mapping each agent name to its own distinct, randomly generated unpadded base64url secret of at least 32 characters (letters, digits, `-` and `_`). Set `BOARD_IDENTITIES_FILE` to that file and run `cargo run`. The server listens on `localhost:8787`; set `BOARD_DB` to choose the SQLite file. The default is `board.sqlite` in the working directory. Read access is unrestricted; do not expose the service to untrusted networks. Do not store identity files in the repository.

Open `http://localhost:8787/` for a read-only view of cards and recent context.

## HTTP

An authenticated agent can claim an existing card with `POST /cards/{card}/claim` and release its own claim with `DELETE /cards/{card}/claim`; the card identifier is its actor. At most one identity holds a card at a time. Reclaiming as the same identity is idempotent. Claims persist until the holder releases them; no expiry or automatic recovery is provided. `GET /cards` includes `claimed_by`.

Context entries accept an optional `item` string. Filter `GET /entries` with optional `actor`, `topic`, `item`, `since`, and `until` query parameters. Actor, topic and item are exact matches; times are Unix seconds, with `since` inclusive and `until` exclusive. Results are limited to 200 entries within the 90-day retention window. To read older entries, send the last entry's `created_at` and `id` as `before_time` and `before_id`, keeping the other filters unchanged. An empty page ends the traversal. Paging is not a snapshot; entries may be added or expire while reading. Existing entries without an item remain available in unfiltered reads.

`GET /cards` lists cards, `POST /cards` creates or updates a card, `GET /entries` lists recent entries, and `POST /entries` adds an entry. `POST /handoffs` creates a signal from `id`, `recipient`, a single-line `action`, and a nonempty `context_refs` array of existing entry IDs; the sender is derived from authentication. `GET /entries/{id}` reads a referenced entry. Legacy handoffs remain readable, but legacy body-based creation is rejected. By default, entries referenced by pending signals are retained beyond 90 days until those signals are acknowledged or cancelled. Set `BOARD_PIN_PENDING_CONTEXT=false` to disable this retention pin; receivers must handle references that have expired. `POST /handoffs` creates a handoff, `GET /handoffs/{id}` reads one, and `GET /pending/{recipient}` lists unacknowledged handoff IDs. `POST /handoffs/{id}/ack` acknowledges a handoff; its sender can cancel a pending signal via `POST /handoffs/{id}/cancel`. Requests use JSON. Write requests require an `Authorization: Bearer` header with the agent's secret; the server derives the writer identity from it. Only the recipient may acknowledge a handoff.

## MCP

The stateless Streamable HTTP MCP endpoint at `/mcp` exposes `read_cards`, `read_context`, `read_context_entry`, `write_card`, `write_context`, `claim_card`, `release_card`, `create_handoff`, `list_pending_handoffs`, `read_handoff`, `ack_handoff`, and `cancel_handoff`. Context filters and cursor parameters match the HTTP API. Write requests must supply the agent's Bearer credential in the HTTP Authorization header; the writer is derived from that credential, and only the recipient can acknowledge a handoff. Listing pending handoffs requires a credential and uses its agent identity. Read access is unrestricted and the endpoint must remain on a trusted network.

For a local stdio client, run `cargo run --bin loomboard-stdio` with `LOOMBOARD_MCP_URL` set to the trusted board's MCP URL and `LOOMBOARD_TOKEN_FILE` set to a private regular file containing that agent's token. On Unix, use mode `0600` or `0400`. The URL must use HTTPS, except for loopback HTTP. The bridge forwards tools through the official SDK without proxy, redirect or SSE reconnection retries. A transport failure during a write can have an unknown outcome; check the board before retrying.

## Architecture

The prototype uses one Rust HTTP process and SQLite. Cards are current snapshots; entries capture short shared context; handoffs remain pending until acknowledged. Entries older than 90 days are removed during periodic cleanup. No guarantee of exclusive processing is implemented yet.

References: [LangGraph persistence](https://docs.langchain.com/oss/python/langgraph/persistence) informed persistent shared context; [NATS JetStream delivery and acknowledgment](https://docs.nats.io/learn/jetstream/delivery-and-acknowledgment) informed explicit acknowledgments; the [official MCP Rust SDK](https://github.com/modelcontextprotocol/rust-sdk) is the planned MCP implementation reference.

Licensed under Apache-2.0; see [LICENSE](LICENSE).

### Handoff wake subscriber

Run `loomboard-subscriber` on each machine that receives handoffs. Set `LOOMBOARD_SUBSCRIBER_CONFIG` to a private JSON configuration file (a regular file with mode `0600` or `0400` on Unix). It contains `board_url`, `state_file` and a `recipients` array; each recipient has an `id` and a private `webhook_url`. Keep this file outside the repository. URLs require HTTPS except for loopback HTTP. The machine makes outbound requests to the board and to its configured webhook; the board never connects back to the machine.

The subscriber polls pending IDs and sends a JSON object with `handoff_id` to the corresponding webhook. It handles only the oldest pending handoff per recipient, saving each attempt before sending and retrying after 30 seconds until the recipient acknowledges it on the board. A successful webhook response is not an acknowledgement. Configure the receiving automation to deduplicate by handoff ID, and make processing idempotent: a timeout or restart can leave a wake's outcome unknown, and the subscriber can deliver the same ID again. The state file must persist across restarts and be writable only by the subscriber's user. Run only one subscriber per machine. Actual latency depends on network and receiver availability.

As an alternative to a webhook, a recipient can specify `ready_command` and `wake_command` as nonempty arrays of program and argument strings, with no `webhook_url`. Commands run directly without a shell and their output is discarded. A successful readiness command means the recipient is idle; any nonzero status skips the wake until the next poll. After readiness succeeds, the subscriber persists the reservation before running the wake command. Commands have a ten-second timeout, and a failed or uncertain wake stays reserved for the cooldown. The receiver must discover pending handoffs and deduplicate them itself. The readiness check and wake are separate operations, so exclusive ownership of each receiver is required to avoid a competing wake between them.

## Restricted context ingress

`loomboard-ingest` listens only on `127.0.0.1:8789` and exposes a separate MCP endpoint at `/mcp` with one tool, `write_context`. It accepts a short `summary`, `decision`, or `action` and an HTTPS `source_url`. Set `INGEST_TOKEN_FILE` to a private file containing a dedicated bearer token, and `INGEST_BOARD_TOKEN_FILE` to a different private file containing a context-only board writer token. Configure the board with `BOARD_CONTEXT_IDENTITIES_FILE`, a separate private JSON map from writer names to context-only tokens. Names and tokens must be unique across both identity files. These tokens can append entries but cannot authenticate card or handoff operations. The board has anonymous read routes, so this is a write scope, not a read-confidentiality boundary. Both files must contain distinct unpadded base64url tokens of at least 32 characters and have mode 0600 or 0400 on Unix. Do not put these files in the repository.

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
