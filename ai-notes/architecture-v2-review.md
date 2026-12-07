# Review of `architecture-v2.md` (2026-12-07)

> **Status:** all points below were applied to `architecture-v2.md` on 2026-12-07 (decisions taken: `minimize_to_tray` defaults to `false`, Replay never auto-arms on launch, `SEG_SECS = 1`, sync via continuous PTS + reference instant). The Phase 5 spike (§6.7) still has to be run.

Checked against the code at the time: `Cargo.toml`, `audio.rs`, `recorder.rs`, `main.rs`.

## In short

- The plan is solid overall: the phase order is right, the `CaptureSpec` seam is good, and cropping with `ddagrab` offsets is the right call for region capture.
- **Phase 5 (Instant Replay) has three design flaws** that would ship bugs: audio/video sync is not "exact", up to 2 s of the end is lost, and "< 500 ms stitch" can't both hold.
- **Window capture is really "record the window's rectangle"**: anything covering it gets recorded, and moving the window breaks it. The UI needs to say that.
- The frame preview's speed numbers are optimistic by about 3–5×. There's a cheap fix.
- A few smaller gaps: a global F10 grab, the "zero idle CPU / no GPU wake" rules vs. Replay, tray v4 message handling, and the `rc.exe` icon route.

---

## Must fix before implementing

### 1. Replay A/V sync: `closed_at` is not the time of the last video frame (§6.2, §6.4 step 5)
The segment muxer closes segment N only when the **first packet of segment N+1** arrives. That packet has already been through the capture → encoder → muxer pipeline (QSV async depth, lookahead), and stdout gets read later still. So `closed_at` is "next keyframe + encoder latency + pipe delay". The offset changes with load and encoder, likely 50–250 ms. Setting `sys_audio_offset = 0.0` bakes that error in. The "within ~100 ms" check in §6.6 may pass on one machine and fail on another.

**Fix:** drop `-reset_timestamps 1` so segments keep the continuous stream timestamps from FFmpeg start. Anchor that stream's t=0 the same way manual recording already does (`reference` instant → `start_offset` in `audio.rs`). Then the stitched clip's first PTS gives you a timestamp you can map to the audio ring. Concat with `-c copy` keeps the PTS. The audio offset then comes from the same mechanism as manual recordings, which is already tested.

### 2. The last 0–2 s before F10 are lost (§6.4 step 1)
Only *closed* segments are stitched, so the segment being written when F10 is pressed (up to 2 s, the moment the user wanted) is missing. Users press the key right *after* the thing happens, so this is the worst possible part to lose.

**Fix:** on F10, record `pressed_at`, then wait for the next segment close (≤ 2 s, or 1 s with `SEG_SECS = 1`), and use that as the end. Show "Saving replay…" in the tray. Update §6.6: the target becomes "saved ≤ ~2.5 s after the press", not "< 500 ms".

### 3. Replay breaks two v1 invariants without saying so (§1 vs §6)
- **Zero idle CPU:** an armed Replay runs FFmpeg + 1–2 WASAPI threads all the time, and the "Replay Armed" status animation would keep `TIMER_UI` at 30 Hz forever. Make the pill static, and state that "armed Replay" is a deliberate exception.
- **No GPU wake on startup:** if `replay_enabled` persists and auto-arms on launch, every startup wakes the GPU (and drains battery on a laptop). Decide: either don't auto-arm on launch (recommended, show "Replay off · click to arm"), or make auto-arm its own setting that's off by default.

### 4. Window capture semantics (§4.2)
A `ddagrab` crop records **whatever is on screen in that rectangle**: a notification, another window on top, or the desktop if the window moves. The rect is also fixed at start. That's fine for v2 (and the WGC note for later is good), but:
- The overlay pill / Ready label should say "Records this area of the screen" so it isn't a surprise.
- Decide what happens if the window moves or closes mid-recording. The cheapest option: check the rect once a second with `DWMWA_EXTENDED_FRAME_BOUNDS` and show a banner "Window moved, recording the original area".
- Phase 5 reuses `CaptureSpec`, so **Phase 5 also depends on Phase 3**. The order table only lists 1 and 2.

---

## Should fix

### 5. Preview speed (§5.1)
"35–70 ms per frame, scrubbing at 10–15 fps" ignores two costs: starting a process on Windows (~30–60 ms with FFmpeg's DLL loading), and decoding up to `fps` frames from the previous keyframe in software. At 3200×2000 and 60 fps that's up to 60 frames, roughly 150–400 ms. Expect 3–5 fps while dragging.
**Fix (still one FFmpeg at a time):**
- While dragging, add `-skip_frame nokey` (keyframe only, so no catch-up decode). Request the exact frame only on `WM_LBUTTONUP`.
- Try `-hwaccel d3d11va` (fall back to software if it errors). This fits with the cached encoder probe.
- If FFmpeg exits early (bad timestamp, EOF), handle a short read without hanging on `read_exact`.

### 6. F10 grabbed system-wide (§3.1)
`RegisterHotKey` takes F10 away from **every** app (F10 is the menu key in many of them, and some games use it). Register `HK_SAVE_REPLAY` only while Replay is armed, and unregister it when disarmed.

### 7. Rebinding edge cases (§3.1)
- `WM_SYSKEYDOWN` with Alt: return 0 and also swallow `WM_SYSCHAR`, otherwise you get the Alt-menu beep.
- `Win+key`: many combos are taken by the shell and never reach the window. `F12` is reserved for debuggers. `PrintScreen` only sends `WM_KEYUP`. Either accept these as "can't bind" or handle PrintScreen on key up.
- Backspace/Delete = clear means Delete can't be bound. That's fine, but say so in the hint text.

### 8. Tray message handling with `NOTIFYICON_VERSION_4` (§2.2)
With v4, the event is in `LOWORD(lParam)` (`NIN_SELECT`, `NIN_KEYSELECT`, `WM_CONTEXTMENU`) and the icon id is in `HIWORD`. The old `WM_LBUTTONUP`/`WM_RBUTTONUP` forms are what v0 sends. Pick v4 and handle only those. The "click the toast to open Review" flow in §6.5 needs `NIN_BALLOONUSERCLICK`, which the plan never mentions.

### 9. `minimize_to_tray` default is undecided (§2.2)
The text says "default `true` … or `false` … recommend `true` when Replay is armed". Pick one. Suggestion: default `false` (classic close), but always hide to tray while Replay is armed, and show a one-time toast "Still running in the tray. Replay is armed."

### 10. Explorer icon without `rc.exe` (§2.1)
This machine has the MSVC toolchain but no `rc.exe` on PATH, so the optional `build.rs` would always skip it. Better: build `app.res` once, commit the binary `.res`, and have `build.rs` just emit `cargo:rustc-link-arg=assets/app.res` (link.exe accepts `.res` directly). No SDK needed at build time, and the build is still pure Cargo.

---

## Small notes

- **Audio ring (§6.3):** use the device's `nSamplesPerSec` (the code already does, see `audio.rs:167`), not a fixed 48 kHz, in `max_bytes` and the RAM estimate. Reuse the existing silence padding (`audio.rs:310-321`) in the ring path, because loopback sends no packets during silence. Give the ring its own sample counter instead of `last_frame_at` from `Instant::now()` at push time (polling jitter is 8 ms + packet size).
- **`-segment_list pipe:1` flushing:** check with a quick test that FFmpeg flushes each line right away rather than buffering it. If it doesn't, `-segment_list_flags live` or watching the folder are the fallbacks.
- **Disk use while armed:** constant encoding to `%TEMP%` at e.g. 20 Mbps is about 9 GB/hour of SSD writes. That's fine, but worth a line in Settings.
- **`CropRect::clamp_even`:** good. Also clamp regions that span monitors (§4.3 says "map to owning monitor", but not whether the rect is clipped or rejected; clip to the monitor with the most area, like Window mode).
- **Cargo features claim (§7):** mostly right (`Dwm`, `Gdi`, `Threading`, `Shell` are already on). `PropVariantToStringAlloc` lives under `Win32_UI_Shell_PropertiesSystem`, so you get it with the feature you're already adding. Process name for the window slug: `QueryFullProcessImageNameW` is in `Threading`, which is already enabled.
- **Window height 640:** check the Review screen with the 150-DIP preview at 640 *before* building Phase 4. It could need more height or a smaller preview.
- **Overlay coordinates:** say explicitly that the overlay works only in **physical pixels** (`UpdateLayeredWindow`), never DIPs. This is the easiest place to break the DPI invariant.

## Suggested order change

1 → 2 → 3 → 4 → 5 still works. Note that 5 needs 3, and that 4 can be built at any time after 2. Do the `-segment_list pipe:1` flush test and the A/V-offset approach (#1) as a small spike **before** committing to Phase 5's design.
