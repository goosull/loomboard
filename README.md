# Loomboard

Loomboard is an experimental shared context board for people and software agents. It stores status cards, short context entries and handoffs in SQLite and offers an HTTP interface. It is under active development and is not ready for production use.

## Quick start

Install a current Rust toolchain and create a private JSON file mapping each agent name to its own distinct, randomly generated unpadded base64url secret of at least 32 characters (letters, digits, `-` and `_`). Set `BOARD_IDENTITIES_FILE` to that file and run `cargo run`. The server listens on `localhost:8787`; set `BOARD_DB` to choose the SQLite file. The default is `board.sqlite` in the working directory. Read access is unrestricted; do not expose the service to untrusted networks. Do not store identity files in the repository.

Open `http://localhost:8787/` for a read-only view of cards and recent context.

## HTTP

An authenticated agent can claim an existing card with `POST /cards/{card}/claim` and release its own claim with `DELETE /cards/{card}/claim`; the card identifier is its actor. At most one identity holds a card at a time. Reclaiming as the same identity is idempotent. Claims persist until the holder releases them; no expiry or automatic recovery is provided. `GET /cards` includes `claimed_by`.

Context entries accept an optional `item` string. Filter `GET /entries` with optional `actor`, `topic`, `item`, `since`, and `until` query parameters. Actor, topic and item are exact matches; times are Unix seconds, with `since` inclusive and `until` exclusive. Results are limited to 200 entries within the 90-day retention window. To read older entries, send the last entry's `created_at` and `id` as `before_time` and `before_id`, keeping the other filters unchanged. An empty page ends the traversal. Paging is not a snapshot; entries may be added or expire while reading. Existing entries without an item remain available in unfiltered reads.

`GET /cards` lists cards, `POST /cards` creates or updates a card, `GET /entries` lists recent entries, and `POST /entries` adds an entry. `POST /handoffs` creates a handoff, `GET /handoffs/{id}` reads one, and `GET /pending/{recipient}` lists unacknowledged handoff IDs. `POST /handoffs/{id}/ack` acknowledges a handoff. Requests use JSON. Write requests require an `Authorization: Bearer` header with the agent's secret; the server derives the writer identity from it. Only the recipient may acknowledge a handoff.

## MCP

The stateless Streamable HTTP MCP endpoint at `/mcp` exposes `read_cards`, `read_context`, `write_card`, `write_context`, `claim_card`, `release_card`, `create_handoff`, and `ack_handoff`. Context filters and cursor parameters match the HTTP API. Write requests must supply the agent's Bearer credential in the HTTP Authorization header; the writer is derived from that credential, and only the recipient can acknowledge a handoff. Read access is unrestricted and the endpoint must remain on a trusted network.

For a local stdio client, run `cargo run --bin loomboard-stdio` with `LOOMBOARD_MCP_URL` set to the trusted board's MCP URL and `LOOMBOARD_TOKEN_FILE` set to a private regular file containing that agent's token. On Unix, use mode `0600` or `0400`. The URL must use HTTPS, except for loopback HTTP. The bridge forwards tools through the official SDK without proxy, redirect or SSE reconnection retries. A transport failure during a write can have an unknown outcome; check the board before retrying.

## Architecture

The prototype uses one Rust HTTP process and SQLite. Cards are current snapshots; entries capture short shared context; handoffs remain pending until acknowledged. Entries older than 90 days are removed during periodic cleanup. No guarantee of exclusive processing is implemented yet.

References: [LangGraph persistence](https://docs.langchain.com/oss/python/langgraph/persistence) informed persistent shared context; [NATS JetStream delivery and acknowledgment](https://docs.nats.io/learn/jetstream/delivery-and-acknowledgment) informed explicit acknowledgments; the [official MCP Rust SDK](https://github.com/modelcontextprotocol/rust-sdk) is the planned MCP implementation reference.

Licensed under Apache-2.0; see [LICENSE](LICENSE).
