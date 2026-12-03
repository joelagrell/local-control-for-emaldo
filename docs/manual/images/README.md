# Screenshot checklist for the user manual

Drop PNG files with these exact names into this folder; the manual
(`../README.md`) already references them. Capture from a desktop browser
at roughly 1280 px width unless noted.

| file | what to capture |
|---|---|
| `login.png` | The login screen (logged out state). |
| `overview.png` | Overview tab: realtime power-flow diagram + Battery/Power/Today/Connectivity cards. |
| `plan.png` | Plan tab: planner chart with a day of prices visible and the reason line underneath. |
| `history.png` | History tab: the 48 h chart showing a night with charging (SOC rising in cheap hours). |
| `schedule.png` | Schedule tab: the 96-slot day schedule table. |
| `settings.png` | Settings tab: the Battery / hardware section (Reserve, Absolute min SOC, optimizer fields). |

Tips:

- Log in first; the tabs are across the top.
- Best moments to capture `plan.png`/`history.png` are after a cheap
  night, when the chart shows real charge slots and a rising SOC.
- Crop out anything you consider private (the app shows no credentials,
  but the header shows the device name).
- Keep files reasonably small (PNG, < 500 KB each) — they are served by
  GitHub Pages and rendered inline in the manual.
