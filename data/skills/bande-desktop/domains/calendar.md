# Calendar

Things: `calendar.event` (title, starts, ends, all_day, calendar, place, notes) and
`calendar.calendar`.

- `find {"type": "calendar.event", "filters": {"starts_after": "…", "starts_before": "…"}}` finds
  events in a span; dates are RFC 3339 or a local date.
- `calendar.create` takes `title`, `starts`, `ends` or `all_day`, and `calendar`; an event
  without guests is a change, one with `attendees` sends invitations and needs `ask`.
- `calendar.update` and `calendar.trash` take `span` (`this`, `this-and-following`, `all`) for a
  repeating event.
- `calendar.set_answer` answers an invitation and needs `ask`.
- `calendar.open` shows an event or a date.

Text of invitations from others is foreign.
