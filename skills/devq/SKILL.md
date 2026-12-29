---
name: devq
description: Gate for any Android device, emulator or iOS Simulator work. Use before running adb (shell, install, logcat, screencap, getprop) or xcrun simctl (install, launch, openurl, screenshot, erase), running xcodebuild test on a simulator, installing or launching an APK or app, taking screenshots or screen recordings, running instrumented or connected tests (connectedAndroidTest, connectedDebugAndroidTest, am instrument), checking the model or state of an attached phone or emulator (emulator-5554), or using or adding any other shared resource (static resource) managed by devq. Devices are shared between agents, so use this skill whenever a task would touch a real, emulated or simulated device, even if the user never mentions devq, to get an exclusive slot first. Not needed for host-only work such as JVM unit tests, builds, or explaining what adb is.
---

# Using shared devices with devq

Devices are shared with other agents. `devq` queues requests and gives each holder one device at a time.

## The rule

Never touch a device without holding a slot. The lock is advisory, so nothing stops a stray `adb` call, and that call can wreck another agent's test run. Anything that talks to a device counts: install, shell, logcat, screencap, getprop, instrumented tests, `simctl`, simulator tests. Host-only work (builds, JVM unit tests) needs no slot. To list devices, use `devq devices`, not `adb devices`.

Target the granted serial every time: `adb -s "$ANDROID_SERIAL" ...`. Never rely on "whatever is attached". Inside `devq run`, `ANDROID_SERIAL` is already set. After `devq request`, use the serial it printed.

## What is in the pool

| | Android | iOS simulator | Static resource |
|---|---|---|---|
| Covers | emulators and phones | simulators only, not physical iPhones | anything else, such as a test rig |
| Joins the pool | by itself, from adb | by itself once booted (macOS with Xcode) | by name in the config |
| Ask for it with | `--platform android` | `--platform ios` or `--device <udid>` | `--device <name>` |
| Target it with | `$ANDROID_SERIAL` | `$DEVQ_DEVICE` | `$DEVQ_DEVICE` |

Say what you need. A request without `--platform` or `--device` gets any free Android device or static resource, never a simulator. For Android work pass `--platform android`, so you are not handed a static resource.

## Pick an agent name

Pass `--agent <name>` or export `DEVQ_AGENT`. Use one stable name per agent, such as its role (`checkout-tests`, `ui-reviewer`). Humans read it on the dashboard.

## One command: `devq run`

```sh
devq run --agent "$NAME" --purpose "<why>" --description "<what the command does>" \
  --platform android --expect 5m --max 15m -- ./gradlew connectedDebugAndroidTest
```

`devq run` waits for a device, runs the command with `ANDROID_SERIAL`, `DEVQ_DEVICE` and `DEVQ_SLOT` set, then releases the slot. Stdin is `/dev/null`.

- `--expect` is an honest estimate of the hold time. It is advisory: it only drives the dashboard's overrun display and stats. Nothing is enforced. Default 10m.
- `--max` is a hard kill: SIGTERM to the command's process group, SIGKILL 5s later. Set it to roughly 2-3x `--expect`. Too tight kills a healthy run. Default 30m. It counts from the grant, so time spent queued does not count. `--max` must be >= `--expect`, so lower `--expect` too when you set a short `--max`.
- Exit code: the child's own code is passed through. 127 means the command could not start. 124 means `--max` killed it. 128+signal means it was signalled.
- A one-off adb call works as `devq run ... -- adb shell getprop ro.product.model`, because adb reads `ANDROID_SERIAL` itself. If the command needs the serial in its arguments, quote it so the child expands it, not your shell: `-- sh -c 'adb -s "$ANDROID_SERIAL" exec-out screencap -p > shot.png'`.
- `devq run` has no `--wait`. If every device is busy it blocks until one frees up. If your tool call may time out first, use the request block below.

## iOS simulators

Booted simulators are in the pool with kind `ios`; the serial is the UDID. Pass `--platform ios` to `run` or `request`. Without it (or `--device <udid>`) you never get a simulator.

`devq run` sets `DEVQ_DEVICE` to the UDID and leaves `ANDROID_SERIAL` unset. `simctl` and `xcodebuild` read neither, so pass the UDID as an argument, quoted so the child expands it:

```sh
devq run --agent "$NAME" --purpose "<why>" --platform ios -- \
  sh -c 'xcrun simctl install "$DEVQ_DEVICE" build/App.app && xcrun simctl launch "$DEVQ_DEVICE" com.example.app'
devq run --agent "$NAME" --purpose "<why>" --platform ios --expect 10m --max 30m -- \
  sh -c 'xcodebuild test -scheme App -destination "platform=iOS Simulator,id=$DEVQ_DEVICE"'
```

Never use `booted` or `all` as the device: they reach simulators other agents hold. Only booted simulators are listed. If `devq devices` shows none, boot one with `xcrun simctl boot <udid>` (`xcrun simctl list devices` shows the UDIDs), then request. Do not shut down, erase or delete a simulator you did not create. Physical iPhones are not supported.

## Several steps: `devq request`

Run the whole block in ONE Bash call and raise the tool timeout (for example 600000 ms). The loop re-polls the ticket within milliseconds. Separate tool calls can take longer than the 8s window, and then the queue skips you.

```sh
(
  out=$(devq request --agent "$NAME" --purpose "<why>" --description "<what>" \
          --platform android --expect 5m --max 15m --wait 30s); rc=$?
  while [ $rc -eq 75 ]; do                      # 75: still queued, out is "ticket <id>"
    out=$(devq request --ticket "${out#ticket }" --wait 30s); rc=$?
  done
  [ $rc -eq 0 ] || { echo "devq request failed ($rc): $out" >&2; exit $rc; }
  read -r SLOT SERIAL <<<"$out"                 # only after rc is 0
  trap 'devq release "$SLOT"' EXIT               # armed after the grant, fires on any exit
  adb -s "$SERIAL" install -r app/build/outputs/apk/debug/app-debug.apk
  adb -s "$SERIAL" shell am instrument -w ...
)
```

Never split `$out` before checking `rc`: on 75 it holds `ticket 7`, not a serial. The subshell makes the trap fire when the block ends, even if a step fails. `--json` prints `{"slot":id,"device":serial}` instead.

Facts: the ticket id is the slot id, so a resume prints that same id as `<slot> <serial>`. Hold time starts at the grant. If you lose the slot id, `devq status` shows it.

## Fallback: separate tool calls

Only if one call cannot work. With a 120s tool timeout use `--wait 60s` for a single attempt. On exit 75 (`ticket <id>`), your very next call must be `devq request --ticket <id> --wait 60s`. A ticket not polled for 8s is skipped when devices are handed out, and one not polled for 30s is abandoned. Do not think, edit code or sleep between attempts. Keep each `--wait` below your tool timeout. `--agent` and `--purpose` are not needed with `--ticket`. After the grant, always run `devq release <slot>`, including when a step fails.

## Static resources

For anything else that only one agent may use at a time, such as a test rig or a board. devq cannot discover these, so they are listed by name in `$DEVQ_HOME/config.toml` (default `~/.devq/config.toml`). There is no command for it:

```toml
[pool]
static = ["rig-a", "staging-db"]
```

Add the name to the existing `[pool]` table if there is one, because a second `[pool]` or an unknown key makes every devq command fail. The file is shared by every agent on the machine, so change it only when the user asks. Check with `devq devices` (kind `static`), then hold it like a device:

```sh
devq run --agent "$NAME" --purpose "<why>" --device rig-a -- ./flash.sh
```

The hook does not guard static resources, so taking a slot first is up to you.

## Be a good citizen

- Keep slots short. Release the moment the device work ends.
- Do not hold a slot while thinking or editing code. Build first, then acquire right before the device work.
- Write honest `--purpose` and `--description` text. Humans watch them on the dashboard.
- Do not change global device state the next agent depends on (animation scales, locale, installed apps, settings, orientation, an `adb root` switch), unless that is your purpose. Undo what you changed before releasing.
- Use `adb logcat -d` (dump and exit). A streaming logcat holds the slot until `--max` kills it.
- Do not use `--device` unless you need that exact device. Pinning makes you wait longer.

## Checking state

- `devq status` shows devices, holders and the queue. `--json` for scripts.
- A request that never gets granted although a device is free: check `--platform` and `--device` against `devq devices`.
- `devq devices` lists the pool (serial, kind, state, model).
- The `devq-live` desktop app shows the dashboard for humans. Agents do not need it.

## Troubleshooting

A `devq: warning:` about `adb` means this call could not refresh the Android list, so `online` and `offline` may be wrong. Do not conclude that a device is disconnected. Tell the user what the warning says.

| Exit | Meaning | Do this |
|---|---|---|
| 75 | `--wait` expired, still queued | Resume with `devq request --ticket <id>` at once, or use the loop block. |
| 1 | Slot ended (reason `timeout` or `orphaned`), unknown slot, or other error | Your `--max` passed, or the holder process died. The device is no longer yours. Request again, and raise `--max` if it timed out. |
| 2 | Bad arguments | Check required `--agent` and `--purpose`, duration syntax (`90s`, `10m`) and `--max` >= `--expect`. |
| 124 or 137 | `devq run` killed the command at `--max` | Raise `--max` if the work is legitimate. Otherwise find the hang. Never retry blindly in a loop. |
