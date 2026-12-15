# Orca adapter

Optional helpers for running Loomboard next to Orca. Nothing here is part of the board core.

## Drift checker

`drift_check.py` compares active decisions that carry `expected_state` with the automations Orca really has. It uses only the Python 3 standard library and the `orca` CLI.

```sh
LOOMBOARD_URL=http://127.0.0.1:PORT python3 adapters/orca/drift_check.py [--environment <name>]... [--apply]
```

- It reads `GET $LOOMBOARD_URL/decisions` (no filters, paged) and keeps rows whose `expected_state` is not null. The shape is `{"automation": "<name or id>", "state": "removed"|"disabled"|"enabled", "cadence": "<rrule or cron, optional>"}`.
- It runs `orca automations list --json` for this machine, plus the same command with `--environment <name>` for each other machine you name.
- `removed` means no automation has that name or id. `disabled` means absent or `enabled=false`. `enabled` means present and enabled. `cadence` must equal the automation's `rrule`, compared case-insensitively. Automations are matched by name or id.
- A malformed `expected_state` (not an object, no automation, unknown state, wrong types, or neither state nor cadence) is listed under `invalid` and skipped. A cadence without a state is report-only: cadence-only edits are not supported. A target matching more than one automation (two machines or two on one machine) and two active decisions that want different states for one automation (`conflicts`, grouped by the matched automation id and machine, even when a decision already matches reality) are reported but never applied.
- stdout is a JSON report: `{checked, ok, drift: [{decision_id, automation, expected, actual, machine}]}`. By default it only reports.
- `--apply` fixes drift only for decisions whose status is exactly `active` (never `waiting-on:*`), and only for the automation the decision names: `orca automations remove <id>`, `orca automations edit <id> --disabled`, or `orca automations edit <id> --trigger <cadence>`. Drift of an `enabled` decision is reported but never fixed. It never creates automations. Each command is printed to stderr as it runs and listed under `applied` in the report.

The report also carries `repeat_corrections_14d`, the `count` from `GET /decisions/corrections?days=14`, or null if that read fails.

It reads every page (`limit=200`, `offset=0,200,...` until a page is shorter than 200) twice. `--apply` is disabled (report only, with `report_only` in the report) unless a `limit=1` probe returns at most one row (the server pages), both reads succeed, and both return the same decision ids and statuses.

Test: `python3 -m unittest adapters/orca/test_drift_check.py` (no network).
