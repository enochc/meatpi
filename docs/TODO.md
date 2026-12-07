# TODO

## Voice assistant

- **Create rules by voice.** Today the voice assistant can only turn existing
  automations on or off, or run them ("turn off the arriving home automation").
  It can't write new ones. Rules are written as YAML in
  `homevoice/home-assistant/arrive-leave.yaml` and installed from
  HomeVoice > Settings > Home & Away. Idea: let the LLM fill in a few fixed
  rule shapes (when I enter/leave a room, at a time, at sunset; turn a device
  on/off), show the result on the phone, and install only after a tap to
  confirm. Free-form YAML from a small local model is too easy to get wrong.

- **Route by command type instead of English keywords** (for
  internationalization). Have the LLM classify each sentence first:
  1. device control or a house question (lights, locks, weather, sensors) ->
     Home Assistant (its Assist pipeline already handles many languages)
  2. anything else (general knowledge, search-style questions) -> an online
     model, e.g. the Gemini API
  Notes: the Gemini app subscription and the Gemini API are separate; an API
  key from Google AI Studio has its own free tier, so check its current limits
  and data-use terms. Sentences sent to Gemini leave the house, so keep device
  control local and maybe add a setting to turn the online fallback off.
  Pairs with the strings.xml work in `Internationalization plan.md`.

## Room presence (BLE)

- Pi heartbeat: each scanner checks in every minute, so the app can show
  "Family Room: online, not hearing this phone" instead of leaving it out.
- Loft Zero hears the phone weakly (-89 dBm vs -66 at the Office two floors
  down). Try "Faster room changes", placement, `RSSI_OFFSET`, or a USB
  Bluetooth adapter. The per-minute "heard Nx" log line shows which helps.
- Maybe keep readings longer than 30 s before calling them stale when the
  phone is in low-power mode (1 broadcast a second).
- Push room changes to the phone while HomeVoice is closed or asleep (would
  need Firebase or UnifiedPush). Live updates while the app is open are done.
- Loft light: also turn it on if I'm already in the loft when the sun sets.
- Kotlin changes from 2026-12-06 (low-power beacon, Faster room changes,
  scanner list in Rooms, live room updates) need a build and a commit.

## Cleanup

- Review Gemini's BLE commits as a whole and simplify where the Wi-Fi room
  map and BLE presence overlap.
- Remove the committed `homevoice/pi-ble/__pycache__` from git
  (`git rm --cached -r homevoice/pi-ble/__pycache__`).
