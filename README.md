# Loomboard

Loomboard is an experimental shared context board for people and software agents. It stores status cards, short context entries and handoffs in SQLite and offers an HTTP interface. It is under active development and is not ready for production use.

## Quick start

Install a current Rust toolchain and run `cargo run`. The server listens on `localhost:8787`; set `BOARD_DB` to choose the SQLite file. The default is `board.sqlite` in the working directory. The server currently has no authentication and must not be exposed to untrusted networks.

## HTTP

`GET /cards` lists cards, `POST /cards` creates or updates a card, `GET /entries` lists recent entries, and `POST /entries` adds an entry. `POST /handoffs` creates a handoff, `GET /handoffs/{id}` reads one, and `GET /pending/{recipient}` lists unacknowledged handoff IDs. `POST /handoffs/{id}/ack` acknowledges a handoff. Requests use JSON.

## MCP

An MCP interface and a local stdio bridge are planned; neither is implemented yet.

## Architecture

The prototype uses one Rust HTTP process and SQLite. Cards are current snapshots; entries capture short shared context; handoffs remain pending until acknowledged. Entries older than 90 days are removed during periodic cleanup. No guarantee of exclusive processing or authenticated writer identity is implemented yet.

References: [LangGraph persistence](https://docs.langchain.com/oss/python/langgraph/persistence) informed persistent shared context; [NATS JetStream delivery and acknowledgment](https://docs.nats.io/learn/jetstream/delivery-and-acknowledgment) informed explicit acknowledgments; the [official MCP Rust SDK](https://github.com/modelcontextprotocol/rust-sdk) is the planned MCP implementation reference.

Licensed under Apache-2.0; see [LICENSE](LICENSE).
