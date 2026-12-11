# Linux

The GTK4 / libadwaita shell goes here (#43).

## Program status, for the shell

The logic is in `baud-client-core`'s `status` module; the shell only draws
it and calls the platform. When the shell exists (#67 left this part for
it), it should:

- Feed each status event to a `StatusModel` (one per server connection),
  and every `StatusUpdate` it returns to a `Notifier`. Feed block moves and
  closes, session and window labels and the host name too.
- Draw the design system's StatusIndicator from `block_summary`,
  `window_summary` (tab indicators on `AdwTabPage`) and `session_summary`
  (sidebar rows), with `Summary::accessible_label` as the accessible name.
- Tell the `Notifier` and a `ViewTracker` which pane is focused in a
  visible, active window (`None` when the window is hidden, unfocused or the
  screen locks), pass it every `StatusUpdate` too (`ViewTracker::on_update`),
  and arm a GLib timeout for `ViewTracker::deadline`.
- Carry out `NotifyAction`s with `GNotification`:
  `g_application_send_notification` with the `NotificationId` as the id,
  the headline as title and the origin as body, priority `HIGH` for
  `Urgency::Interrupt` and `LOW` for `Quiet`, a default action that focuses
  the pane, and `g_application_withdraw_notification` for `Withdraw`.
- Pass a monotonic time (`g_get_monotonic_time`, as a `Duration` since
  start-up) to every call that takes `now`.
