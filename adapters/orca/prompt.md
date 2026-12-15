# Record owner decisions on Loomboard

Run `python3 <adapter folder>/collect.py`. It prints a JSON list of new owner comments on Orca items: `event`, `link`, `title`, `question` (the bot comment the owner answered, if any) and `text`. Emails, secret-looking strings, URL query strings, ids and long numbers are already masked and each field is capped. If it prints nothing, stop.

For each event, write zero or one decision record:

- Skip chit-chat, thanks, plain acknowledgements, questions the owner asks, image-only comments and replies that only make sense as a one-off nudge.
- Keep decisions (a pick, an approval, a rejection), waits (the owner says to hold until someone or something) and instructions (a rule or direction for bots, projects or automations).
- `text`: one short sentence (at most 500 characters) that summarizes the decision in the owner's own language and terms. Read `question` for context. Never store the owner's raw text, quotes longer than a few words, masked values, secrets or personal data.
- `tags`: two to five topic words (each at most 64 characters) from `title`, plus the kind: `decision`, `wait` or `instruction`. Never use a masked value, name or number as a tag.
- `scope`: the bot or project names the decision applies to; an empty list when it applies everywhere.
- `status`: `active`, or `waiting-on:<who>` for a wait.
- `expected_state`: only when the decision is about one specific automation and `orca automations list --json` (plus `--environment <name>` for each paired machine) shows which one. Shape: `{"automation": "<id>", "state": "enabled"|"disabled"|"removed", "cadence": "<rrule>"}`. Use the automation's `id`. Write `state` only when the owner stated it; for a decision that only sets a schedule, write `automation` and `cadence` without `state`. Add `cadence` only when the automation's current `rrule` already matches the decision, copied exactly. Use `removed` only when the owner said to delete it. Otherwise leave `expected_state` out. These records feed the drift report only.
- `source_url`: the event's `link`. `dedupe_key`: the event's `event`.

Before each write, call `search_decisions` with `q` set to one or two key words (every word must match the text or tags). If an active decision on the same subject says something different and the new one replaces it, call `record_decision` with `supersedes_id` set to the old id; that retires the old one in the same write, so do not also call `supersede_decision`. Otherwise call `record_decision`. It answers `decision saved: <id>`; a repeated `dedupe_key` answers with the existing id and changes nothing.

After an event is recorded or skipped, run `python3 <adapter folder>/collect.py --ack <event> [<event> ...]`. Do not ack an event whose write failed; it comes back on the next run.

Do not create items, send messages or ask the owner anything. Finish with one line: events read, records written, records superseded, events skipped.
