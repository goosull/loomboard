# Orca adapter

Optional helpers for running Loomboard next to Orca. Nothing here is part of the board core.

## Drift checker

`loomboard drift-check` compares decisions that carry `expected_state` with the automations Orca really has. It uses the `orca` CLI.

```sh
loomboard drift-check [--board http://127.0.0.1:PORT] [--environment <name>]... [--apply]
```

- It reads `GET <board>/decisions` (`--board`, or `LOOMBOARD_URL` when omitted) (no filters, paged) and keeps rows whose `expected_state` is not null. The shape is `{"automation": "<name or id>", "state": "removed"|"disabled"|"enabled", "cadence": "<rrule or cron, optional>"}`.
- It runs `orca automations list --json --environment local` for this machine (so an inherited `ORCA_ENVIRONMENT` or `ORCA_PAIRING_CODE` cannot redirect it), plus the same command with `--environment <name>` for each other machine you name, once per name.
- `removed` means no automation has that name or id. `disabled` means absent or `enabled=false`. `enabled` means present and enabled. `cadence` must equal the automation's `rrule`, compared case-insensitively. Automations are matched by name or id.
- A malformed `expected_state` (not an object, no automation, unknown state, wrong types, or neither state nor cadence) is listed under `invalid` and skipped. Two active decisions that disagree about the state or cadence of one automation are listed under `conflicts`, grouped by automation ID and environment, even when one decision already matches reality.
- stdout is a JSON report with `checked`, `ok`, and `drift` entries containing `decision_id`, `automation`, `expected`, `actual`, and `machine`.
- `--apply` is accepted for compatibility and produces a report with `applied: []` and a `report_only` reason. The decisions API authenticates board writers. Applying drift requires a trusted owner authorization source that can verify a fresh, explicit, active approval for the exact automation ID, action (including the proposed cadence for cadence changes), and environment. The checker has no such source.

The report also carries `repeat_corrections_14d`, the `count` from `GET /decisions/corrections?days=14`, or null if that read fails.

It uses a `limit=1` probe to check pagination and reads pages of 200 with offsets `0,200,...` until a page is shorter than 200. It compares decision IDs and statuses across two reads when the probe confirms paging. Pagination or read inconsistencies are shown in `report_only`.

If you still run the legacy Python checker, omit `--apply` until you replace it with this version.

Test: `cargo test --bin loomboard drift` (no network).

## Decision capture

This folder also captures owner decisions from Orca items into the decision ledger. Unattended capture takes only structured picks: an owner answer to a Needs-you ask whose trimmed text is exactly one option label of the ask, or, for an ask with several questions, whose lines are each exactly a label of their question in order. This is an exact-label match because Orca records no selection field on an answer. For each pick it keeps the bot-written ask question and the picked label. Quotes, multiword capitalized names and names after words like `member` or `customer` are masked in the question, then emails, secret-looking strings, URL query strings, ids and long numbers are masked and every field is capped by `scrub.py`. Everything else is dropped: free-text answers, item titles, other comments, support or member notes and `MEMORY.md` files.

Free-text decisions are recorded by Chief or the owning bot with `record_decision`, in its own words and without member data.

`python3 adapters/orca/collect.py` prints new picks on the items of every local bot as JSON (`event`, `at`, `link`, `picks` of `question` and `picked`) and exits 1 when there are none, so it can be an Orca automation `--precheck`; its state lives in `~/.local/state/loomboard-orca-adapter/`. The automation prompt in `adapters/orca/prompt.md` turns each event into at most one summarized record and acks it with `collect.py --ack <event>`. For a backfill, `collect.py --days 14` prints candidates without touching the state. Tests: `python3 -m unittest discover -s adapters/orca/tests`.

Adapter records carry no `expected_state` for now. It will be added only after the core apply gate ships, the one that verifies a current owner decision and the exact automation id. Until then these records give `drift-check` nothing to report or apply.
