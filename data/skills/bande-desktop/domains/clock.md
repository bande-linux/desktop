# Clock

Things: `clock.alarm` (time, date, label, enabled, repeats), `clock.timer` (length, left, state)
and `clock.city`.

- `clock.start_timer` takes a `length` such as `PT25M`; `clock.pause_timer`, `resume_timer` and
  `stop_timer` take the timer.
- `clock.create_alarm` takes `time` (`07:30`) and `date`; `clock.update_alarm`,
  `clock.trash_alarm` and `clock.restore_alarm` change one.
- `clock.compute_time` gives the time in another city found with `find {"type": "clock.city"}`.

Dismissing or snoozing an alarm you did not make needs `ask`.
