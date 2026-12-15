# Record owner decisions on Loomboard

Run `python3 <adapter folder>/collect.py`. It prints a JSON list of new owner picks on Needs-you asks: `event`, `link` and `picks`, a list of `question` (the bot's ask question) and `picked` (the option label the owner chose). Quotes, names, emails, secret-looking strings, URL query strings, ids and long numbers are already masked and each field is capped. Free-text answers are never in this list. If it prints nothing, stop.

For each event, write zero or one decision record:

- Skip an event when its subject or scope cannot be determined from `question` and `picked`, for example a bare `Yes` or `Approve` whose question does not name what is approved, and picks that only make sense as a one-off nudge.
- Keep decisions (a pick, an approval, a rejection), waits (a pick to hold until someone or something) and instructions (a pick that sets a rule or direction for bots, projects or automations).
- `text`: one short sentence (at most 500 characters) that summarizes the decision in the owner's own language and terms, from `question` and `picked` only. Never copy the question verbatim, and never store masked values, secrets or personal data.
- `tags`: two to five topic words (each at most 64 characters) from `question` and `picked`, plus the kind: `decision`, `wait` or `instruction`. Never use a masked value, name or number as a tag.
- `scope`: the bot or project names the decision applies to; an empty list when it applies everywhere.
- `status`: `active`, or `waiting-on:<who>` for a wait.
- Never write `expected_state`. It will be added only after the core apply gate ships.
- `source_url`: the event's `link`. `dedupe_key`: the event's `event`.

Before each write, call `search_decisions` with `q` set to one or two key words (every word must match the text or tags). If an active decision on the same subject says something different and the new one replaces it, call `record_decision` with `supersedes_id` set to the old id; that retires the old one in the same write, so do not also call `supersede_decision`. Otherwise call `record_decision`. It answers `decision saved: <id>`; a repeated `dedupe_key` answers with the existing id and changes nothing.

After an event is recorded or skipped, run `python3 <adapter folder>/collect.py --ack <event> [<event> ...]`. Do not ack an event whose write failed; it comes back on the next run.

Do not create items, send messages or ask the owner anything. Finish with one line: events read, records written, records superseded, events skipped.
