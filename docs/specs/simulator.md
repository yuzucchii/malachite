# iOS Simulator widget, its services and its agent tools

**Built (2026-12-23), macOS only:** a first version of the widget. `crates/mlc-sim` lists, boots and shuts down iPhone
and iPad simulators and, through `idb_companion`, streams the screen (JPEG) and sends touch, scroll, keys and buttons.
`crates/mlc-ui-sim` is the widget `simulator`, which draws the device from `data/devices.json`. It talks to `mlc-sim`
directly, inside the app's process. `docs/ARCHITECTURE.md` describes both crates.

**Not built:** everything else in this document: the daemon service and with it the `sim_*` tools, agents seeing and
sharing the device, `mlc sim`, H.264, Apple's artwork from Xcode, rotation (after a turn, taps land wrong), recording,
erasing and creating devices. Names of those files, types, requests and settings are proposals until they exist.

This is the design to build from. What the dock gives a widget today is in `docs/specs/widgets.md`. Facts about tools of this Mac
were checked by running them (section 2, 2026-12-18; the versions and the device list again on 2026-12-23).

What can be done today without Malachite's help: an agent may run `xcodebuild` and `xcrun simctl` in its shell.

```sh
python3 script/gen-devices.py --check        # up to date: 90 devices
xcrun simctl list devices booted
```

## 0.1 The owner's requirement of 2026-12-23: macOS only

"A widget for Xcode, for the iPhone Simulator; it should work with the iPad Simulator too if possible. Omit this widget
on both Windows and Linux, simply don't install it." So on any system but macOS the feature is **not there**, not merely
hidden. Where this contradicts a sentence below (3.1 decision 10, 5.3 "Not macOS"), this section wins.

| part | on macOS | elsewhere |
|---|---|---|
| crates `mlc-sim`, `mlc-ui-sim` | built | the library is empty (`#![cfg(target_os = "macos")]`) and has no dependencies |
| dependencies on those two crates, `tonic`, `prost`, `plist`, `objc2-*` for them | declared under `[target.'cfg(target_os = "macos")'.dependencies]` | not in the dependency graph |
| daemon service `sim`, `mlc sim`, the `sim_*` tools and their prompt, client helpers, UI state and mock, widget registration, launcher entry, command, settings section | compiled | not compiled |
| `mlc-protocol` `sim` types and requests | compiled | compiled too: the wire contract is one for all systems (a Mac app may talk to a Linux daemon) |

A daemon that is not on macOS answers every simulator request with its ordinary "not supported" error, which the app
already reads as "this daemon has no simulator". A saved layout that holds a `simulator` tab opens elsewhere as the dock's
ordinary placeholder for an unknown kind. The check is `cargo tree --target x86_64-unknown-linux-gnu` and
`--target x86_64-pc-windows-msvc`: neither crate nor its dependencies may appear.

## 0. The goal

A **Simulator widget** (dock kind `simulator`) that shows a live iOS, iPadOS or iPhone Duo simulator inside Malachite,
drawn inside the full device shape (bezel, rounded corners, camera island, side buttons). The person taps, drags,
scrolls and types on it. The same device is driven by agents through `sim_*` tools, and the person sees what the
agent does (a tap ripple, the element it aimed at, a "@name is controlling the simulator" banner); when the person
touches the device the agent yields. Underneath: a headless crate `mlc-sim` (device catalog, `simctl` wrapper, a gRPC
client for Meta's `idb_companion`, frame framing, a fake for tests), a daemon service `sim` that owns the devices and
decides who may touch them, and a GPUI crate `mlc-ui-sim` for the widget.

## 1. Requirements restated

Statements a test or a person can check. The ids are used by the work packages (section 7).

| id | statement | how it is checked |
|---|---|---|
| R1 | A widget of kind `simulator` can be placed anywhere in the dock (any pane, any split, tabbed, resized, moved with the same arrows as every other widget), several at once, each showing its own device. It declares a minimum size, scales its device to the pane, and survives layout save/restore. | UI test with `Dock` snapshot round trip; offscreen layout at 3 pane sizes |
| R2 | The screen is live: what the device draws shows up in the widget within 150 ms (p95) while something moves, and a static screen costs (almost) nothing. | frame timestamps (section 5.6); idle CPU measurement |
| R3 | The person can touch the device: click is a tap, drag is a drag, wheel and two-finger scroll scroll, Option-drag is a two-finger pinch, and the keyboard types into the focused field. Coordinates are right in every orientation and on every device shape. | `geometry` unit tests; integrator taps corners and center in portrait and landscape |
| R4 | The same device is driven by agents through tools (`sim_*`), for Claude Code agents over MCP and for chat-loop agents, with the same arguments and results. | tool schema tests; daemon e2e with a fake companion |
| R5 | The person sees what the agent does: a tap ripple at the point, the element it targeted outlined and named, typed text announced, and a banner "@name is controlling the simulator" for as long as the agent holds the device. | widget tests on `SimActivity` events; offscreen render |
| R6 | A human touch or key press takes over at once; the agent's call in flight stops with a clear message and the agent can ask what the person did. Two agents never interleave their gestures. | control unit tests (section 3.7) |
| R7 | Every device Xcode offers is drawn in its full shape: bezel, corner radius, camera cut-out, buttons, for iPhone, iPad, iPhone Duo (Xcode has no artwork for it: drawn from numbers), older devices and the ones Xcode adds next year. | catalog test over all device types of the machine (section 6.6) |
| R8 | A device picker lists the devices that exist, with state; boot and shut down; create one from any supported device type; rotate; light and dark appearance; hinge for the Duo. | picker tests with the fake; live proof |
| R9 | It works for iPhone, iPad, iPhone Duo and the rest of the 90 phone and tablet types in this Xcode (45 iPhones, 1 iPod touch, 44 iPads). | catalog test |
| R10 | Every missing piece (no Xcode, no runtime, no device booted, no companion) is an empty state with one clear action. Nothing crashes, nothing hangs. | state tests with fakes |
| R11 | Hidden means free: when the widget is not rendered (hidden tab, closed pane) or the window is not presented, the frame stream stops within 2 seconds and costs nothing. | daemon test on stream refcount; UI test on drop |
| R12 | Builds: an agent can build with `xcodebuild`, install the `.app`, launch it, and the person watches the app launch in the widget. | live proof (section 7.4) |
| R13 | Nothing of Apple's artwork is shipped in the repository; it is read from the person's own Xcode at run time. | repository check (no `.pdf`, no chrome PNGs) |
| R14 | Everything works on the mock (`malachite --mock`): a fake device draws a test pattern, so the widget and its states can be built and reviewed with no simulator. | mock tests |

## 2. What was verified on this machine, and what the skill provides

Date of the checks: 2026-12-18. Machine: Apple silicon, Darwin 27.2. Nothing was booted, shut down, installed or
deleted; the only process started was one `idb_companion` for a shut-down simulator, stopped by its pid afterwards
(2.3).

### 2.1 Toolchain

| command | result |
|---|---|
| `xcodebuild -version`, `xcode-select -p` | Xcode 27.3, build 27C47, `/Applications/Xcode.app/Contents/Developer` |
| `ls /Applications/Xcode.app/Contents/Applications` | Accessibility Inspector, Create ML, **DeviceHub**, FileMerge, Icon Composer, Instruments. There is **no Simulator.app** (the skill's README says the same for Xcode 27: DeviceHub replaced it, and quitting DeviceHub shuts down the simulator it hosts; the second half is the skill's claim, not checked here). |
| `xcrun simctl help` | subcommands include boot, shutdown, create, clone, erase, delete, install, launch, terminate, openurl, listapps, spawn, io, ui, location, privacy, push, pbcopy, pbpaste, status_bar, runtime, keychain, appinfo, get_app_container. There is no `bootstatus`. |
| `xcrun simctl io help` | `enumerate`, `poll`, `recordVideo [--codec=h264\|hevc] [--display] [--mask=ignored\|alpha\|black]`, `screenshot [--type=png\|tiff\|bmp\|gif\|jpeg] [--display] [--mask=...] <file or - for stdout>`, `screenConfig [--display] power\|geometry`. `--display` accepts id, name, UUID or `internal`/`external`; a device with several displays needs it. |
| `xcrun simctl ui help` | `appearance [light\|dark]`, `increase_contrast [enabled\|disabled]`, `content_size [increment\|decrement\|<size>]`. |
| `xcrun simctl help boot` / `create` / `launch` / `openurl` / `install` | `boot <device> [--arch=] [--disabledJob=] [--enabledJob=]` (no headless flag; the skill's README says booting with `simctl boot` is how to boot without a window, which this machine's help does not contradict); `create <name> <device type id> [<runtime id>]`; `launch [--console] [--stdout=] [--terminate-running-process] <device> <bundle id> [args]` with `SIMCTL_CHILD_` environment prefix; `openurl <device> <URL>`; `install <device> <path>`. |
| `xcrun simctl list -j devicetypes runtimes devices` | 133 device types: iPhone 46, iPad 44, Apple Watch 32, Apple TV 9, Apple Vision 2. Of the 90 iPhone and iPad rows, 1 is the iPod touch. Two iOS runtimes: `iOS-27-2` (27.2, build 24B8117, 63 supported device types, among them iPhone 17 Pro, iPhone 18 Pro, iPhone Air, iPad Pro 13-inch (M5)) and `iOS-27-2-iPhone19-4` (27.2, build 24B91016s, **only iPhone Duo**). 12 simulators exist, all `Shutdown` (iPhone 17, 17e, 18 Pro, 18 Pro Max, Air, Duo, iPad A16, Air 11 and 13 (M4), Pro 11 and 13 (M5), mini (A20 Pro)). **No iPhone 17 Pro device exists**: the device type is supported, so `simctl create` must make one. |
| `xcrun simctl list devices booted` | no device booted. |
| `python3 --version`, `which -a idb idb_companion` | Python 3.15.2 (`/opt/homebrew/bin/python3`); `idb`: not found; `idb_companion`: `/opt/homebrew/bin/idb_companion`. |
| `python3 -c "import idb"` | `ModuleNotFoundError`. The Python client is not installed. |

### 2.2 idb on this machine, and what that means

* Homebrew has the metapackage `idb 1.7.8` and the formula `idb-companion 1.7.8` (tap `facebook/fb`); `idb-cli` (the
  Python client, which the metapackage's README says provides `idb`) is **not** installed (`brew list --versions idb
  idb-cli` printed only `idb 1.7.8`; `/opt/homebrew/Cellar/idb/1.7.8/share/idb/README.md` is the metapackage note).
* `idb_companion --version` prints `{"build_date":"Nov 1 2026","build_time":"15:33:23"}`; the binary is a Mach-O
  arm64 executable, links CoreSimulator (weak), AVFoundation, VideoToolbox, IOSurface, Metal; the Cellar directory is
  112 MB.
* `idb_companion --help`: modes `--udid UDID|mac|only`, `--boot`, `--reboot`, `--shutdown`, `--erase`, `--clean`,
  `--delete`, `--create`, `--clone`, `--list 1`; options `--grpc-port` (default 10882), `--grpc-domain-sock PATH`
  ("will supersede TCP binding"), `--idle-shutdown-time SECS`, `--terminate-offline`, `--log-file-path`,
  `--log-level`, `--headless`, `--device-set-path`, `--tls-cert-path`.
* `idb_companion --list 1` printed the 12 simulators (all `Shutdown`) but took more than 5 seconds ("No devices
  appeared within 5.0s of creating the device set"). **Decision: never use it for discovery**; `simctl list -j` is
  instant.
* **gRPC over a Unix domain socket works.** `idb_companion --udid 59CC5414-… --grpc-domain-sock <path>
  --idle-shutdown-time 20` (target: the shut-down iPhone 17) created the socket within 3 seconds and logged
  `Swift server started on [unix]…`. `curl --http2-prior-knowledge --unix-socket <path> -H 'content-type:
  application/grpc' -H 'te: trailers' --data-binary <5 zero bytes> http://localhost/idb.CompanionService/describe`
  answered `HTTP/2 200`, `grpc-status: 0`, 172 bytes that decode (by hand) to: udid, name "iPhone 17", state
  "Shutdown", target type "simulator", "iOS 27.2", screen 1206 x 2622 px, density 3.0, 402 x 874 points. These bytes are
  meant as the unit-test fixture for the describe decoder (package P0b); they are not in the repository, so capture them again. The first run ended through `--idle-shutdown-time 25`
  ("No activity for 25s; signalling idle", socket removed); the second I stopped by its pid. No companion is left
  running (`pgrep -fl idb_companion`: none).
* **What it means.** The companion binary is all Malachite needs. The Python `idb` client is needed only by the
  skill's scripts (every tap, swipe, type and accessibility read in them shells out to `idb ui ...`, see
  `~/.claude/skills/ios-simulator-skill/scripts/common/idb_utils.py`), so on this machine the skill's interactive
  scripts cannot run today, while its `simctl`-only scripts (boot, shutdown, launch, openurl, screenshots, appearance,
  location, push, privacy) and the `xcodebuild` wrapper can. Malachite does not use the Python client and does not
  depend on Python: it speaks to the companion directly.
* Companion versus Xcode 27: the skill's README says a companion older than 1.5.1 cannot find `SimulatorKit` under the
  Xcode 27 layout (taps do nothing while reads work). This machine has 1.7.8. Whether 1.7.8 drives Xcode 27.3 is **not
  verified** (needs a booted device).

### 2.3 The protocol (`idb.proto`)

Fetched anonymously from `raw.githubusercontent.com/facebook/idb/main/proto/idb.proto` (2219 lines). The header says
"licensed under the MIT license"; the repository `LICENSE` begins "MIT License, Copyright (c) Meta Platforms, Inc.
and affiliates". `service CompanionService` has 60 RPCs. The ones this design uses:

| RPC | shape | what for |
|---|---|---|
| `describe` | unary | target, state, `screen_dimensions` (px, density, points), `displays` (id, name, active, integrated, px size, density; an iPhone Duo reports "LCD" and "LCD-1") |
| `video_stream` | bidirectional: `Start{file_path, fps, format, compression_quality, scale_factor, avg_bitrate, key_frame_rate}` then `Stop`; answers `Payload.data` chunks | the live screen. Formats: `H264`, `RBGA` (sic), `MJPEG`, `MINICAP`, `I420` |
| `hid` | client stream of `HIDEvent`, one `HIDResponse` at the end | touch down/up at a point, button (apple pay, home, lock, side, siri, play/pause, volume up/down, eject), key (usage code), text, swipe, delay, pinch, orientation, shake, hinge |
| `accessibility_info` | unary, JSON string out | what is on screen; formats legacy, nested, complete; `point` to ask about one spot; backends ax, axbridge, axbridge_persistent, ax_coresimulator; `filter` interactable; `match`; `depth` |
| `accessibility_action` | unary | tap/scroll/set_value/drag/wait on an element found by marker (label, unique id, value, ...) |
| `screenshot` | unary | PNG/JPEG/TIFF, `crop`, `scale_factor` or `fit{max_width,max_height}`, units points or pixels, returns `screen_scale` |
| `set_orientation`, `get_orientation`, `set_hinge_angle`, `hinge_angle` | unary | rotate; fold the Duo (0 closed to 180 flat) |
| `launch` (stream), `terminate`, `list_apps`, `uninstall`, `install` (stream), `open_url`, `log` (stream), `lock_screen`, `setting`, `set_location`, `send_notification`, `focus` | | app and device control; the same things `simctl` offers |

What the proto does not say, taken from the companion source (`facebook/idb`, MIT, read as data; not executed):

* `FBVideoCore/Writers/JPEGFrameWriters.swift`: **MINICAP** = a one-time 24-byte header (version 1, header size 24,
  pid, display and virtual width and height as little-endian u32, orientation, quirks), then every JPEG frame preceded
  by its length as little-endian u32; **MJPEG** = JPEGs back to back (consumers split on markers); **RBGA** = raw BGRA
  pixels, unframed (row padding included in the data size).
* `CompanionLib/SwiftServer/Translation/VideoStreamRequestTranslation.swift`: zero `fps` means "the display's own
  rate" and a variable-rate stream (a frame only when the framebuffer changed, `FBSimulatorVideo/Stream/
  SimulatorVideoStream.swift` "lazy" cadence); `H264` is Annex-B; `I420` falls back to H264; zero `scale_factor`
  means unscaled. `VideoStreamMethodHandler.swift`: an empty `file_path` streams to the caller; the client must send
  `stop` (closing the request stream is an error). The stream follows the surface of the active display and
  "switches between displays" (relevant to the Duo).
* `FBSimulatorControl/HID/SimulatorHIDEvent.swift`: a swipe is a series of touch-**down** events at successive points
  followed by one touch-up; so **sending DOWN at a new point while the finger is down is a move**. There is no move
  event in the proto; live dragging is built from it.

The skill (`conorluddy/ios-simulator-skill`, version 1.8.0 installed; the GitHub API reports licence MIT, last push
2026-11-08, 1367 stars) is documented in 2.4; its `LICENSE.md` begins "MIT License, Copyright (c) 2025 Conor Luddy" (fetched).
Ideas and tool coverage are taken from it; **no skill code is copied**.

### 2.4 The skill: what each script does and needs

Read: `SKILL.md`, `scripts/*.py` (31 tools, 17.5 k lines with helpers), `scripts/common/*`, `scripts/xcode/*`,
`scripts/native/duo.m`, `agents/openai.yaml`, README and AGENTS.md from GitHub.

* Needs: macOS 15+, Xcode 26+, Apple silicon, Python 3.12+, `idb` 1.5.1+ (`brew install facebook/fb/idb`: client +
  companion), Pillow for visual diffs only.
* Navigation strategy it teaches (and this design keeps): read the accessibility elements first (10 to 50 tokens),
  find by label, id or type, screenshots only when needed and then downscaled (`full` ~5 k tokens, `half` ~1.6 k,
  `quarter` ~0.8 k).
* Element JSON it reads from `idb ui describe-all --json --nested`: `type`, `AXLabel`, `AXValue`, `AXUniqueId`,
  `frame {x,y,width,height}` (points), `enabled`, `traits`, `role`, `children`. Known upstream trouble it works around
  (`SKILL.md`, "Known upstream idb issues"): `describe-all` sometimes returns only the application node on iOS 26+ (idb#964;
  fix: the `axbridge` backend, which also turns on the device's accessibility automation mode and does not restore
  it), accessibility custom actions are listed but cannot be performed (idb#978).

Parity table (script to Malachite):

| skill script(s) | Malachite |
|---|---|
| `sim_health_check.sh` | `SimToolchain` probe and the empty states (5.3) |
| `simctl_boot`, `simctl_shutdown`, `simctl_create` | `sim_boot`, `sim_shutdown`; creation is part of `sim_boot` and the picker |
| `simctl_erase`, `simctl_delete` | person only (picker, with a confirmation); never an agent tool |
| `sim_list`, `simulator_selector` | `sim_list`, default device choice (3.9) |
| `screen_mapper`, `navigator`, `accessibility_audit` | `sim_describe`, `sim_tap` by element, label or id; the audit is later (not v1) |
| `gesture` | `sim_swipe` (swipe, scroll), `sim_tap` (`count`, `hold_ms`); shake and rotate in `sim_button` and `sim_set`; pinch later |
| `keyboard` | `sim_type`, `sim_button` |
| `app_launcher` | `sim_launch`, `sim_install`, `sim_open_url` |
| `log_monitor`, `hang_watcher` | `sim_logs`; the hang recorder is later |
| `app_state_capture`, `test_recorder`, `visual_diff` | `sim_screenshot`; the rest later |
| `appearance`, `location` | `sim_set` |
| `duo` (private Objective-C helper) | `sim_set` hinge and orientation through the companion's own `set_hinge_angle` and `set_orientation` RPCs: no private-API helper |
| `status_bar`, `push_notification`, `privacy_manager`, `clipboard`, `media`, `container`, `model_inspector`, `localization_audit` | not in v1 (agents may call `xcrun simctl ...` through their shell; `xcrun` is classed as a dev tool by `crates/mlc-policy/src/classify.rs`) |
| `build_and_test` | agents run `xcodebuild` in their shell (3.8), then `sim_install` and `sim_launch` |

### 2.5 Device chrome and masks (where the full device shape comes from)

* `/Library/Developer/CoreSimulator/Profiles/DeviceTypes/*.simdevicetype` (133 bundles, 5.2 MB for the whole
  `CoreSimulator` directory) each have `Contents/Resources/profile.plist` and `capabilities.plist`. For `iPhone 17
  Pro`: `chromeIdentifier = com.apple.dt.devicekit.chrome.phone11`, `framebufferMask = 4E5532ED-…` (also present as a
  PDF in the bundle), `sensorBarImage = sensor_bar_class_04` (a PDF), `modelIdentifier = iPhone18,1`;
  `capabilities.plist`: `DeviceCornerRadius = 62`, `displays[0]` = `width 1206, height 2622, scale 3, hdpi 460,
  cornerRadius* 62, refreshRate 60`, plus further display entries (TVOut, CarPlay, a "Resizable" scene display).
* **`/Library/Developer/DeviceKit/Chrome/<id>.devicechrome`**: 30 bundles (phone, phone2..phone15, tablet,
  tablet2..tablet6, watch*), 5.1 MB in total, installed with Xcode's device support (they are not under `Xcode.app`; the
  `DeviceKit` directory was last modified 2026-12-18). Each has `Contents/Resources/chrome.json` plus PDFs. Keys: `identifier`,
  `images` (`topLeft, top, topRight, right, bottomRight, bottom, bottomLeft, left`, optional `composite`, `screen`,
  `sizing {leftWidth,rightWidth,topHeight,bottomHeight}`, `padding {width,height}`, `devicePadding {top,left,bottom,
  right}`), `paths.simpleOutsideBorder {insets, cornerRadiusX, cornerRadiusY}`, `inputs[]` (buttons: `name`,
  `accessibilityTitle`, `type` button|switch|crown, `usagePage`, `usage`, `image`, `imageDown`, `anchor`
  left|right|top|bottom, `align`, `offsets.normal {x,y}` and `.rollover`), `resizeRects[]`.
  `phone11` (iPhone 16 Pro, 17, 17 Pro, 18 Pro): sizing 18 on all sides, corner radius 80, a composite of **436 x 908
  pt** (the screen is 402 x 874 pt, so 17 pt per side), inputs `action`, `volume-up`, `volume-down` (left), `power`
  (right) with HID usages (page 12, usage 233 / 234 / 48; the action button is page 11, usage 45).
  `phone15` (iPhone Duo cover): sizing 26/22/14/14 (left/right/top/bottom), composite 514 x 706 pt, inputs at the top
  and right. `tablet5` (iPad Pro M4 and M5): sizing 46, corner radius 75, no composite (8 slice PDFs: 96 x 96 corners,
  2 px edge strips), inputs `volume-up`, `volume-down` (right) and `power` (top).
* `/Library/Developer/DeviceKit/chrome_map.plist`: 195 entries, model identifier (for example `iPad8,1`) to
  `ChromeIdentifier` and `FramebufferIdentifier`. `/Library/Developer/DeviceKit/FramebufferMasks/<UUID>.pdf`: 32 masks;
  the one named by iPhone 17 Pro's profile is byte-identical to the one inside its simdevicetype (`cmp`).
* All 90 iPhone, iPad and iPod types name one of 20 chromes (`phone` .. `phone13`, `phone15`, `tablet` ..
  `tablet6`; `phone14` is used only by the Duo's inner display). 67 of 90 have a framebuffer mask (the 23 without are
  the home-button devices); 36 have a sensor bar image. **On every Dynamic Island device that image is an empty page**: iOS
  draws the island itself. The size and place of the island in `devices.json` are estimates.
* **The iPhone Duo has two displays** (`capabilities.plist`): `primary` "LCD" 1398 x 2034 px at 3x (466 x 678 pt),
  chrome `phone15`, mask corners 8 (upper and lower left) and 59 (right); and `primary-1` "LCD-1" 2007 x 2853 px at
  3x (669 x 951 pt), chrome `phone14`, corner radius 55, `nativeOrientation 270`. It is also the only device on the
  second runtime. Its two chromes are a flat orange placeholder with the word "unreleased", not artwork; only their sizes
  can be used.
* Rendering: `sips -s format png "<file>.pdf" --out x.png` renders a chrome PDF at its point size in 0.13 s
  (PhoneComposite 436 x 908 px; the 17 Pro mask 1206 x 2622 px with an alpha channel; a corner slice 110 x 110 px).
  Looking at the result (read as a picture): the composite is the bezel with the whole interior **opaque black**, so the
  frame is painted over it, clipped by the mask (the mask is alpha 0 in the rounded corners and 255 elsewhere; pixel
  samples checked). Xcode's own artwork is therefore "composite, then screen, then sensor bar".

### 2.6 Xcode's MCP server (`mcpbridge`)

* `xcrun --find mcpbridge` finds `Xcode.app/Contents/Developer/usr/bin/mcpbridge` (arm64). `xcrun mcpbridge --help`:
  "STDIO Bridge for Xcode MCP Tools ... acts as a STDIO bridge between MCP clients and Xcode's MCP tool service";
  environment `MCP_XCODE_PID`, `MCP_XCODE_SESSION_ID`; one subcommand, `run-agent` (launch a coding agent with Xcode
  configuration; `skills`, `plugin`). `mcp-server` and `lldb-mcp` sit next to it.
* Apple's page "Giving external agents access to Xcode" (fetched from `developer.apple.com/tutorials/data/...`):
  the person must choose Xcode > Settings > Intelligence > "Allow External Agents to Use Xcode Tools" (Always or
  While Xcode is Open), register with `claude mcp add --transport stdio xcode -- xcrun mcpbridge`, and have the project
  open in Xcode; "Xcode alerts you when the external agent connects".
* Xcode was **not running** (`pgrep -x Xcode`), so `tools/list` was not called and **the tool names were not
  verified**: `strings` on `mcpbridge` shows no tool names (the bridge forwards to the Xcode process). Consequence for
  the design: the Xcode MCP is optional, detection only in v1 (3.8).

### 2.7 Crates and GPUI facts

* crates.io (API, 2026-12-18): `tonic 0.14.11`, `tonic-prost 0.14.11`, `prost 0.14.6`, `protox 0.10.0`,
  `prost-build 0.14.6`, `objc2-video-toolbox 0.3.2`, `objc2-core-graphics 0.3.2`, `objc2-core-media 0.3.2`, `plist 1.10.5`,
  `zune-jpeg 0.5.17`. `tonic`'s features: `default = router, transport, codegen`; `channel` = `h2, hyper (client),
  hyper-util, tower, tokio (time), hyper-timeout` and nothing server side; `server` and `router` (axum) are separate.
  `tonic-prost-build` has `compile_fds` (docs.rs, 200). `protox` depends on `miette, prost-reflect, prost-types,
  protox-parse, thiserror`.
* `Cargo.lock` of this worktree already has `h2`, `hyper`, `hyper-util 0.1.22`, `tower 0.5.3`, `tokio-util 0.7.20`,
  `zune-jpeg 0.5.17`, `objc2-core-video 0.3.2`, `objc2-core-graphics 0.3.2`, `objc2-core-foundation 0.3.2`; it has
  **no** `tonic`, `tonic-prost`, `prost`, `objc2-video-toolbox`, `objc2-core-media`, `plist`. Compile time of these was
  not measured.
* GPUI: `gpui::surface(CFRetained<CVPixelBuffer>)` exists (`gpui/crates/gpui/src/elements/surface.rs`) and draws a
  Metal texture straight from the buffer; the Metal renderer accepts only
  `kCVPixelFormatType_420YpCbCr8BiPlanarFullRange` (`gpui/crates/gpui_renderer_metal/src/metal_renderer.rs`).
  `Window::observe_window_visibility` reports `Visible`/`Hidden` from `NSWindow.occlusionState` on macOS
  (`gpui/crates/gpui/src/window.rs`). Pinch events exist (`interactive.rs`).
  Image decoding for `img` goes through `ImageDecoder` and `RenderImage` (used by
  `crates/mlc-ui-chat/src/chat/attachments.rs`).

### 2.8 Not verified (needs a booted device)

Live video (frame format in practice, latency, first-frame time), HID (taps, the drag-as-repeated-DOWN behaviour, whether
the `hid` stream applies events as they arrive or after it closes), `accessibility_info` output, `simctl io
screenshot`, `simctl spawn ... log`, boot time, rotation and hinge RPCs on Xcode 27.3, whether `video_stream` follows the
Duo's display change. Everything of this kind is written as a requirement with a test that the integrator runs
(7.4) and is listed again in section 8.

## 3. Architecture

### 3.1 Decisions

1. **The daemon owns the devices.** One `sim` service in `mlcd` owns every companion process, every frame stream and
   all input to a device. The widget and the agents are clients of the same service. This is the only way to make
   "the person sees what the agent does" and "a human touch takes over" true: a single place sees every action.
   Consequence: agents do not call `simctl` or `idb` from their shell for interaction (they still can for the
   non-interactive things in the skill's list; nothing breaks, the banner just does not show).
2. **The companion binary, spoken to directly.** `mlc-sim` talks gRPC to `idb_companion` over a Unix domain socket,
   from Rust: `tonic` (feature `channel`, no server, no router) with hand-written `prost` messages for the roughly 35
   messages used, and no `build.rs`, no `protoc`, no `protox`. Reasons: (a) verified above, the socket works with plain
   HTTP/2; (b) the proto is MIT, 2219 lines, and we use about 20 of its 60 RPCs; hand-written structs are about 400 lines
   and a test checks every field number against the vendored `.proto` text, so drift is caught; (c) `protox` pulls
   `miette`, `prost-reflect`, `protox-parse` into every build for no gain once the code is written. Shelling out to
   the `idb` CLI is rejected: it does not exist on this machine, it needs Python, and it costs a process per tap.
   The test fixture is the real `describe` answer captured in 2.2. If the proto changes, the field-number test fails
   and P0b updates the structs (the generator path with `protox` + `tonic-prost-build::compile_fds` is the documented
   plan B).
3. **Video: H.264 into VideoToolbox into a GPUI surface, JPEG as the first milestone and the fallback.** The
   daemon relays the companion's encoded bytes without decoding them; the widget decodes. H.264 (Annex-B) is small
   (about 1 to 8 Mbit/s), decodes on the GPU media engine, and produces `CVPixelBuffer`s that GPUI paints without a CPU
   copy (2.7). MINICAP JPEG is trivial to frame (length-prefixed) and decodes anywhere, but each frame is decoded on
   the CPU and uploaded. Build order: JPEG first (the whole system works end to end), H.264 second, behind the setting
   `sim.video = auto|h264|jpeg` (`auto`: h264, falling back to jpeg for the session when the decoder cannot start).
4. **Input is normalized.** The widget sends points as `(u, v)` in 0..1 of the screen as drawn, plus the phase; the
   daemon turns them into device points using the size it last read from the companion (orientation included). Agents
   send device points (what `sim_describe` printed) or an element; the same mapping applies. One place knows the
   geometry.
5. **Frames travel on their own socket.** Frames are not JSON events. The daemon serves a media socket
   (`paths::sim_media_socket()`, mode 0600 in a 0700 directory) with a small binary framing (3.4); a person opens it
   with a single-use ticket obtained through the normal RPC socket. `Event`s carry only small JSON.
6. **Control is a lease.** At any moment a device is held by nobody, a person, or one agent; the person always wins
   (3.7).
7. **Screens cost tokens, so they are opt-in.** `sim_describe` (a compact element list) is how agents look;
   `sim_screenshot` saves a downscaled file and returns its path (3.10, 4.4).
8. **Apple's artwork is read, never shipped.** Chrome (bezel) art is converted from the person's local Xcode at run
   time into a cache; a procedural frame drawn from a geometry table is the fallback (section 6).
9. **The widget never touches the system.** Booting, shutting down, creating and erasing are requests to the daemon;
   the widget has no `Command`.
10. **Only macOS.** On other systems nothing of it is built or installed (section 0.1). Only the wire types are there.

### 3.2 Crates and modules

```
mlc-protocol  sim.rs                 contract: types, requests, events (section 4)       (shared contract, additive)
mlc-sim       (new, headless)        depends on mlc-protocol only (+ tonic, prost, plist, objc2-core-graphics)
   traits.rs        contract traits: Simctl, CompanionApi, VideoSource, CompanionLauncher
   catalog.rs       device catalog: devices.json loader, live derivation from the user's plists, lookup
   simctl.rs        RealSimctl: `xcrun simctl` with timeouts and JSON parsing; companion process supervision (companion.rs)
   companion.rs     find the binary, spawn it per device on a UDS, wait ready, log, idle shutdown, kill
   idb/proto.rs     hand-written prost messages (+ proto/idb.proto vendored, LICENSE-idb)
   idb/client.rs    CompanionApi over tonic: describe, screenshot, hid, accessibility_info, launch, open_url, ...
   idb/video.rs     VideoSource over `video_stream`
   stream.rs        framing: Annex-B NAL splitter, access-unit assembler, MINICAP parser, GOP cache, drop policy
   elements.rs      accessibility JSON to compact elements; filters; the text format agents read
   chrome.rs        chrome importer: DeviceKit chrome + masks -> cached PNG art + FrameArt (macOS; sips fallback)
   fake/            in-process fake companion (tonic server, dev only) and FakeSimctl; scripted scenes
   data/devices.json  geometry table (script/gen-devices.py)
mlc-daemon    sim/ (new module)      service: sessions.rs, media.rs, control.rs, input.rs, calls.rs, handlers.rs, env.rs
mlc-agent     tools/sim.rs           tool definitions and argument checks; reaches the daemon only through AgentEnv::sim
mlc-client    sim.rs                 typed helpers (devices, boot, watch, input, call) + the media-socket reader
mlc-cli       sim.rs                 `mlc sim ...` (also the way to prove the stack with no GUI)
mlc-ui-state  sim.rs, mock/sim.rs    entities (devices, control, activity, elements), actions, mock with a test-pattern device
mlc-ui-sim    (new, GPUI)            geometry.rs, art.rs, frame.rs, media.rs, decode_jpeg.rs, decode_h264.rs, present.rs,
                                      input.rs, keys.rs, toolbar.rs, picker.rs, states.rs, overlay.rs, widget.rs
mlc-ui-app    app/sim.rs             registration (kind, launcher command, settings section)
```

Layering (CLAUDE.md): `mlc-sim` depends only on `mlc-protocol` and is wired only by `mlc-daemon` (so the UI never
depends on it: everything the UI needs crosses the wire, including the device geometry and the chrome art paths).
`mlc-ui-sim` depends on `theme`, `kit`, `workspace`, `state`, `protocol`, `client` (never `nav`, `chat`, `mlc-sim`).
`mlc-agent` reaches the world only through `AgentEnv` (a new defaulted method, like `web_search` at
`crates/mlc-agent/src/env.rs`, daemon side `crates/mlc-daemon/src/env.rs`).

### 3.3 The whole picture

```
                        person                                     agents
              ┌──────────────────────────┐        Claude Code over MCP        chat loop
              │ Simulator widget (GPUI)  │   mcp__malachite__sim_*  ──►  InvokeTool ──►┐   tools/sim.rs
              │  frame · input · overlay │                                              │     │ AgentEnv::sim
              └──┬───────────┬───────────┘                                              ▼     ▼
   media socket  │           │ RPC socket (JSON, mlc-client)                    ┌──────────────────────────┐
   H.264/JPEG    │           │ SimInput, SimWatch, SimBoot, events              │ mlcd  sim service        │
                 │           └────────────────────────────────────────────────► │  calls (one entry point) │
                 └────────────────────────────────────────────────────────────  │  control (lease, order)  │
                        encoded bytes only, fan-out of one stream               │  sessions (per device)   │
                                                                                 │  media relay (refcount)  │
                                                                                 └───────┬───────────┬──────┘
                                                                          xcrun simctl   │           │ gRPC over UDS (tonic)
                                                                    (boot, list, install,│           ▼
                                                                     launch, log, ...)   │   idb_companion --udid U --grpc-domain-sock S
                                                                                         ▼           │ SimulatorKit / CoreSimulator (private)
                                                                                    CoreSimulatorService ◄─────────────► device (framebuffer, HID)
```

### 3.4 Frames: companion to texture

**Source.** One `video_stream` per booted device that has at least one watcher. Start request: `format = H264`
(milestone 1: `MINICAP`), `fps = 0` (variable rate: a frame only when the framebuffer changed, so a static screen sends
nothing), `scale_factor` from the watcher's size (below), `key_frame_rate = 1.0` second, `avg_bitrate` 4 Mbit/s
(unverified starting point). Empty `file_path`, so frames come back as `VideoStreamResponse.payload.data` chunks.

**Scale.** `max_width_px` is what the widget wants on screen (its screen rectangle in physical pixels, rounded up to
the next 64): `scale_factor = clamp(max_width_px / device_width_px, 0.25, 1.0)`. A phone at 3x whose widget shows it
at 400 logical points on a 2x display asks for 800 of 1206 px, scale 0.66. The widget re-asks only when the needed
width changes by more than 25 percent (the daemon restarts the stream and tells watchers with a `Format` frame and a
discontinuity flag). Several watchers of one device use the largest request.

**Relay.** `mlc-sim::stream` assembles the companion's byte chunks into whole units without decoding anything:
Annex-B access units (split on start codes; a unit starts at the first NAL after an access-unit delimiter or at a
new picture; SPS/PPS kept) or MINICAP frames (24-byte header once, then `u32 length + JPEG`). The daemon keeps for each
device the last SPS/PPS and the **GOP since the last IDR** (capped at 4 MiB; with a keyframe every second and a lazy
stream an idle screen holds a few KiB), so a watcher that arrives later (or a tab switched back) starts from the next
frame it is sent without asking the companion for a keyframe. Fan-out shares one `bytes::Bytes` between watchers. A
watcher whose socket backs up (queue over 6 units or 4 MiB) loses frames: for JPEG the oldest are dropped; for H.264
everything until the next IDR is dropped and the next unit carries the discontinuity flag, so its decoder flushes and
waits for a keyframe. The daemon never blocks on a slow watcher and never buffers without bound.

**Media socket framing** (little-endian; one connection per watcher; written by `mlc-daemon/src/sim/media.rs`, read by
`mlc-ui-sim/src/media.rs`; both use `mlc_protocol::sim::media` so there is one implementation of the header):

```
client -> server, first line, JSON + '\n':   {"v":1,"ticket":"<32 hex>"}                  (ticket from SimWatch; single use; 30 s)
client -> server, later lines, JSON + '\n':  {"resize":{"max_width_px":800}}  {"fps_cap":30}  {"pause":true}  {"pause":false}
server -> client, repeated:
   u32 magic  = 0x4D4C464D            ("MLFM")
   u8  kind   = 1 Format  2 H264Config  3 H264Unit  4 Jpeg  5 Status
   u8  flags  : bit0 keyframe, bit1 discontinuity (decoder must flush), bit2 end of stream
   u16 reserved = 0
   u32 len    : payload bytes, at most 16 MiB (anything larger closes the connection)
   u64 pts_us : daemon monotonic clock when the companion's unit arrived (latency statistics)
   payload
Format  = JSON {"codec":"h264"|"jpeg","width_px":..,"height_px":..,"density":3.0,"display":"primary","orientation":"portrait"}
Status  = JSON {"state":"waiting"|"paused"|"ended"|"error","message":".."}      ("waiting": device booted, no frame yet)
```

**Decode and present** (`mlc-ui-sim`). `media.rs` reads the socket on a background thread (never the GPUI main
thread), `decode_*.rs` produce a `Frame`, `present.rs` hands the newest `Frame` to the widget with `cx.notify()` only
when a new frame arrived and keeps no more than 2 frames (latest wins; a late frame is dropped, not queued).

* H.264: `VTDecompressionSession` created from the SPS/PPS (`CMVideoFormatDescriptionCreateFromH264ParameterSets`),
  Annex-B converted to length-prefixed in place, output pixel format requested as
  `420YpCbCr8BiPlanarFullRange` (the only format GPUI's Metal renderer accepts), result drawn with
  `gpui::surface(CVPixelBuffer)`. A new SPS (the Duo changes display, a resize) rebuilds the session. If
  `VTDecompressionSessionCreate` or a frame fails 3 times in a row, the session switches to JPEG for the rest of its
  life and says so in the status line.
* JPEG: decoded with GPUI's `ImageDecoder` on a background thread into a `RenderImage`, drawn with `img`; the
  previous image is released with `cx.drop_image` and out of the atlas (as the chat attachments do).
* Copies: companion to daemon (one read into `Bytes`), daemon to widget (kernel copy over the Unix socket), into the
  `CMBlockBuffer` (one), decoder to `IOSurface` and Metal texture (none: `CVMetalTextureCache`). No pixel is touched by
  the CPU on the H.264 path.

**Frame rate targets.** Follow the device (up to 60 per second; ProMotion devices report 60 in `capabilities.plist`
`refreshRate`). `fps_cap` 30 when the widget is not the focused pane, 60 when it is. Static screen: zero frames.

**Hidden means free (R11).** The dock drops the entity of a widget that is not rendered
(`docs/ARCHITECTURE.md`, Resource discipline: Dock keeps only `save_state`). The widget's `Drop` closes its media socket;
the daemon's per-device watcher count falls; **1.5 seconds** after the last watcher left (so switching tabs does not
restart the stream) the daemon sends `stop` and drops the GOP cache. Also, when `window.observe_window_visibility`
says `Hidden` (minimized, fully covered, other Space, display asleep) the widget sends `{"pause":true}` and the daemon
treats it as no watcher; `Visible` resumes. The companion process stays alive (about zero cost) until its idle
shutdown. The widget draws its last frame dimmed with a "Paused" chip while paused, never a black rectangle.

**Without a companion** (not installed, or crashed): the daemon runs a poll source instead,
`xcrun simctl io <udid> screenshot --type=jpeg --mask=ignored -` every 400 ms while watched, framed as JPEG units. That
gives the person a view (about 2 to 3 frames per second, view only, status line "View only: touch needs the idb
companion"), and agents a screenshot. Input and `sim_describe` are refused with the install instruction.

**Multi-display (Duo).** `describe.displays` lists both; the companion's stream follows the active display, and a
size change arrives as a new `Format` frame. `simctl io screenshot --display=<id>` selects a display explicitly (only
the poll source and `sim_screenshot` use it). The skill warns that an inactive display may capture black frames and
that touch routing on the inner display is unverified; both are in section 8.

### 3.5 Input: widget to HID

All human input goes `widget -> Request::SimInput -> control -> companion hid`.

* **Pointer.** `SimInput::Pointer { phase: Down|Move|Up, u, v, finger: 0|1 }` with `(u, v)` in 0..1 of the screen
  rectangle as drawn. The daemon maps to points with the **latest known screen size in the current orientation**
  (`screen_pt`, refreshed from `describe` after every orientation change and from each `Format`'s size divided by its
  density), clamps to the screen, and sends touch events on one long-lived `hid` stream per device (opened on the
  first touch, closed 2 s after the last): Down is `press touch DOWN`, Move is another DOWN at the new point (the
  mechanism read from `SimulatorHIDEvent.swift`, 2.3), Up is `press touch UP`. Moves are coalesced by the widget to
  at most 120 per second and by the daemon to the latest per 8 ms. If a drag lasts 20 s without Up (a lost mouse-up), the
  daemon lifts the finger.
* **Corners.** A pointer position outside the screen rectangle but inside the device frame is not a touch: it is the
  bezel (buttons are hit-tested there, section 5.1). A position in the rounded corner cut-out of the mask, or in the
  camera island, is still a valid touch (the system draws there): only the screen rectangle matters, not the mask.
* **Scroll.** Wheel and two-finger trackpad deltas become a short swipe from the pointer position (Down, a few Moves
  by `delta * 1 pt`, Up) per gesture burst, ended 80 ms after the last delta. Natural scrolling is the system's.
* **Pinch.** Option held while dragging draws two fingers mirrored around the screen center (`finger: 0|1`); the
  trackpad pinch event (`PinchEvent`) sends `SimInput::Pinch { u, v, scale, phase }`, which the daemon performs as two
  mirrored touch tracks, or as the companion's `HIDPinch`. Which of the two works in practice is unverified.
* **Keyboard.** Printable text is sent as `HIDText` (companion capability `hid_text`; layout empty = the device's) in
  chunks of up to 64 characters; special keys (return, delete, tab, escape, arrows, home/end) as `HIDKey` usage
  codes (HID keyboard page: Return 0x28, Escape 0x29, Delete 0x2A, Tab 0x2B, arrows 0x4F..0x52); a modifier chord is
  key down for the modifiers, the key, key up in reverse. Text the layout cannot produce (emoji, CJK) is pasted: the
  daemon runs `simctl pbcopy` and sends Command+V (unverified fallback). Hardware buttons: home, lock/power, side,
  siri, volume up and down, apple pay map one to one to `HIDButtonType`; the Action and Mute switches of the chrome
  have no `HIDButtonType` and are drawn disabled with the tooltip "Not available through idb".
* **Rotate.** `set_orientation` with the HID orientation (portrait, portrait upside down, landscape left, landscape
  right), not a bitmap trick; the widget draws the frame rotated when the **frame size flips**, not when it asked.
  Coordinate mapping in landscape is the part the integrator checks with four corners and the center against
  `sim_describe` frames (7.4).
* **Hinge (Duo).** `set_hinge_angle` (0 to 180). Closed shows the cover display, open the inner one, both with
  the drawn frame (Xcode has no artwork for the Duo, 2.5).

### 3.6 Accessibility elements: for agents, and as an overlay for people

One call, `accessibility_info` (format `NESTED`, `filter = INTERACTABLE` for the default read, `COMPLETE` when the
person turns the overlay to "all"), returns JSON. `mlc-sim::elements` parses it (untrusted input: never panics, depth
and count bounded: 12 levels, 5000 nodes) into `SimElement { id, kind, label, value, identifier, frame, enabled,
interactive }` with `frame` in device points. The daemon keeps the **last snapshot per device** with a version number;
`sim_tap { element: 3 }` refers to the snapshot the same agent last read. Rules from the skill, kept: interactive leaf
elements rank above containers that share a label; if labelled elements cover under 10 percent of the screen the read
is repeated once with the `AXBRIDGE` backend (it also sees web views and system alerts; side effect on the device: the
accessibility automation mode stays on, which the daemon reports in `sim_status`). A read that returns only the
application root is retried once, then reported as "the accessibility read returned nothing useful" with the same
hint (idb#964).

The overlay (people): the widget asks for a snapshot when the toggle is on (and again 400 ms after a tap, a swipe or a
launch, at most 2 per second), draws a thin outline per interactive element and a chip with the label on hover. Reading
does not take control; it costs the companion an accessibility walk, so it is off by default and rate-limited.

### 3.7 Who holds the device

State per device: `holder: None | Person | Agent(AgentId)`, `since`, `lease_until`.

* **Agent action.** Takes a per-device async mutex (so two agents' gestures never interleave; first come, first
  served). If the holder is `Person` and the person touched the device less than `sim.human_grace_ms` (3000) ago, the
  call waits for the grace to end for at most 3 s, then returns an error result: "The person is using the simulator
  (last touch 1.2 s ago). Try again in a few seconds, or ask them." If the holder is another agent whose lease is
  live, the call waits for the mutex up to 10 s, then: "@other is driving the simulator." A successful action sets
  `holder = Agent(id)` for 8 s (renewed by each call). A swipe or drag in progress checks for takeover between steps.
* **Person input.** Never waits. It sets `holder = Person`, aborts the agent gesture in flight (the agent's call
  returns "The person took over the simulator while this was running; nothing more was sent"), drops queued agent
  actions of that device with the same message, and records the person's touch time.
* **Idle.** The holder returns to `None` 8 s after the last agent action and 3 s after the last person input.
* **Events.** `Event::SimControlChanged { device, control }` on every change; `Event::SimActivity` for every agent
  action (before it runs: `phase: Started`, after: `Done` or `Failed`), for the person's taps and key bursts (kind and
  point; **typed text is never put in an event**, only its length), so the widget draws the ripple and the banner, and
  `sim_status` can say what the person did last.
* **What the person did, for the agent.** While an agent used the device in the last 10 minutes (`agent_interest`),
  the daemon resolves each person tap to the element under it by asking `accessibility_info` with `point` **before**
  sending the touch (one small read, best effort, 150 ms budget), and keeps the last 10 person actions
  (`tap "Wi-Fi" 12 s ago`, `typed 8 characters 9 s ago`, `scrolled`) for `sim_status`. This is how an agent learns "what
  the human wants to do" without watching pixels.
* **Setting `sim.agent_control`**: `on` (default: agents may drive), `ask` (first use per agent and device raises a
  `PermissionRequest` with `PermissionSubject::Tool { name: "sim_*" }`, scope once or agent, through the existing
  approvals), `off` (tools answer "Agents may not drive the simulator (Settings > Simulator)"). Limits: at most 120
  actions per agent per minute (`sim.agent_max_actions_per_min`), a hard guard against loops on top of the preset's
  loop detection.

### 3.8 Builds

* Agents build with `xcodebuild` in their shell, in the agent's working copy: `xcodebuild -project/-workspace ...
  -scheme S -destination 'id=<udid>' -derivedDataPath "$CARGO_TARGET_DIR/xcode" -quiet build`. `CARGO_TARGET_DIR`
  is the agent's build folder that the daemon already sets; it stays after the task and is packed when nobody uses it
  (`docs/specs/build-store.md`). `Library/Developer/Xcode/DerivedData` is in the sandbox's writable cache list
  (`crates/mlc-policy/src/sandbox.rs`). `sim_status` prints the exact destination string and an example command so
  models do not have to guess. The skill's `build_and_test.py` can be used by agents that have the skill (its build
  path needs only `xcodebuild` and `xcresulttool`, not idb); this design does not depend on it.
* `sim_install { app_path }` takes the built `.app` (a directory), checks that the canonical path is inside the
  agent's working copy or its target directory (the daemon is not sandboxed, so this check is the guard), runs
  `simctl install`, and with `launch: true` launches by the bundle id read from the app's `Info.plist`.
  `sim_launch { bundle_id }` launches. Both emit `SimActivity` kinds `Install` and `Launch` ("Installing MyApp...",
  "Launching com.example.MyApp"), and the person watches the app come up in the live frames.
* **Xcode MCP.** If `xcrun mcpbridge` exists (file check) and Xcode is running (`pgrep -x Xcode`),
  `SimToolchain.mcp_bridge` is true and Settings > Simulator shows "Xcode MCP: available" with Apple's one-line setup
  command to copy. v1 **never connects** to it: connecting makes Xcode alert the person, and the tool names were not
  verified (2.6). The recommendation for a later version: use it only for what `xcodebuild` is bad at (build issues in
  the navigator, SwiftUI previews), discovered from `tools/list` at run time and offered to agents as
  `mcp__xcode__*` by the person's own `claude mcp add`, not through `sim_*`. Builds that matter here go through
  `xcodebuild`, which works with no Xcode window open.

### 3.9 Companion and device lifecycle

* **Finding the binary**: `sim.companion_path` setting, `$MLC_IDB_COMPANION`, `which idb_companion`,
  `/opt/homebrew/bin`, `/usr/local/bin`. Version from `--version` (JSON `build_date`); no version compare, since the
  tool prints a date (the skill's 1.5.1 floor is shown in the empty state text only).
* **Per device**: when a device becomes `Booted` (seen through `simctl list -j devices`, polled every 2 s while any
  widget or agent session exists, every 10 s otherwise, and right after our own boot) the service starts
  `idb_companion --udid <udid> --grpc-domain-sock <sock> --idle-shutdown-time 600 --log-file-path <log> --log-level
  info` and waits until the socket accepts a gRPC `describe` (10 s). `<sock>` is `paths::sim_dir()/s/<first 8 chars
  of udid>.sock`, falling back to `/tmp/mlc-sim-<uid>/<8>.sock` when the path would exceed 100 bytes (socket paths
  are limited to 104 bytes). `--terminate-offline` is not used: the service restarts the companion if the device is
  still booted.
* **Supervision** (CLAUDE.md: every spawned process has an end): the environment carries
  `mlc_protocol::subzero::tag_env_here(&ProcOwner::Other("sim-companion:<udid8>"), LifetimeKind::Lease, None, None)`,
  own process group, `report_spawn`, lease renewed every 30 s while the device is booted and watched or used, stopped
  (SIGTERM, then SIGKILL after 3 s) when the device is not booted or after 10 minutes without a watcher or a call.
  The log (bounded to 2 MiB, one rotation) is under `paths::sim_dir()/logs/`.
* **Devices Malachite booted** are tracked (`owner = Malachite`) and shut down after `sim.idle_shutdown_minutes` (30;
  0 turns it off) with no watcher and no agent action; devices booted by someone else (`External`) are never shut down
  by the service on its own, and an agent's `sim_shutdown` of an external device is refused ("the person booted this
  one; ask them"); the person can shut down any device from the picker.
* **Boot** = `simctl boot <udid>`, then poll `simctl spawn <udid> launchctl list` until it succeeds (the skill's
  readiness test, `simctl_boot.py`), then companion start, then the first frame. Progress states: Booting, Starting
  companion, Waiting for the first frame. Cold boot time is not measured (section 8); the UI shows a spinner and
  elapsed seconds, never a fixed promise.
* **Default device** (empty state action, `sim_boot` with no argument): the booted device if one exists; else the
  newest "Pro" iPhone the newest iOS runtime supports (today: iPhone 18 Pro, which exists here as a device), else
  any iPhone; created as `Malachite <type name>` when no device of that type exists.
* **Existing devices and runtimes are never modified** other than boot/shutdown; erase and delete are person-only
  actions in the picker with a confirmation, and are refused for devices not created by Malachite unless the person
  confirms by typing the name.

### 3.10 Screenshots, recordings, files

* `sim_screenshot` and the widget's camera button run `simctl io <udid> screenshot --type=<png|jpeg> --mask=ignored`
  (so the file is the plain rectangle; `--mask=alpha` for the person's copy with rounded corners) to a temp file in
  the data directory, scale it with the companion's own `screenshot` RPC when the companion is up
  (`fit.max_width`, no CPU work in the daemon), and move it to `paths::target_dir(cat, agent)/sim-shots/<udid8>-<ms>.png`
  for an agent, or to a place the person picks for the widget.
  Files are bounded (at most 20 per agent, oldest removed).
* **Record** (widget only, v1): `simctl io <udid> recordVideo --codec=h264 --force <file>` as a supervised child (tag,
  process group, `report_spawn`), stopped with SIGINT (documented in `simctl io help`), saved to
  `~/Movies/Malachite/Simulator <date>.mov`. At most one per device. Not an agent tool.
* **Disk**: `paths::sim_dir()` holds sockets, logs, the chrome cache (a few MB per chrome, 6.1) and nothing else; all
  of it is rebuilt on demand and removable.

### 3.11 Settings and environment

`sim.enabled` (true), `sim.video` (`auto`|`h264`|`jpeg`), `sim.agent_control` (`on`|`ask`|`off`), `sim.human_grace_ms`
(3000), `sim.idle_shutdown_minutes` (30), `sim.fps_max` (60), `sim.agent_max_actions_per_min` (120),
`sim.companion_path`, `sim.xcode_mcp` (`detect`|`off`). Environment: `MLC_SIM=off` (service disabled), `MLC_IDB_COMPANION`,
`MLC_SIM_LIVE=1` (enables the ignored live tests). Tests set `MLC_HOME` to a temp dir as everywhere.

## 4. Wire additions, agent tools, guardrails

### 4.1 `mlc-protocol` (additive; written by the lead in Phase 0)

New module `crates/mlc-protocol/src/sim.rs`, re-exported from `lib.rs`; new `Request`, `Response` and `Event` variants
in `rpc.rs` (additive: older daemons answer "unsupported request", which the UI store already treats as "feature not
available", `docs/ARCHITECTURE.md` mlc-ui-state, ManageAction probe; a probe `SimDevices` on connect turns the whole
widget into "Update Malachite" the same way). `Event::category()` (`crates/mlc-protocol/src/rpc.rs`) returns `None` for every sim event
(global). Names respect the porcelain rule (`crates/mlc-cli/tests/porcelain_terms.rs` bans words such as
`epoch segment pack repack cruft unreachable mark sweep ref refs gc garbage object blob tree`, and request or command
names shaped like `gc fsck prune repack compact vacuum collect`): that is why the accessibility "tree" is called
`elements` everywhere in names, help text and schemas, and why nothing is called `compact`.

Types (sketch; field names are the contract, derives as everywhere: `Clone, Debug, PartialEq, Serialize,
Deserialize`, `#[serde(default)]` on every field added after the first release):

```rust
// Toolchain and devices
pub struct SimToolchain { pub platform_ok: bool, pub xcode: Option<XcodeInfo>, pub runtimes: Vec<SimRuntime>,
                          pub companion: Option<CompanionBinary>, pub mcp_bridge: bool, pub problem: Option<SimProblem> }
pub enum SimProblem { UnsupportedPlatform, NoXcode, NoRuntime, NoCompanion }       // NoCompanion is a degraded mode, not a stop
pub struct XcodeInfo { pub path: String, pub version: String, pub build: String }
pub struct SimRuntime { pub id: String, pub name: String, pub version: String, pub build: String, pub available: bool }
pub struct CompanionBinary { pub path: String, pub build_date: String }
pub struct SimDeviceType { pub id: String, pub name: String, pub family: DeviceFamily, pub model: String,
                           pub runtimes: Vec<String>, pub spec: DeviceSpec }         // spec: 6.3
pub enum DeviceFamily { Phone, Tablet, Foldable, Other }
pub struct SimDevice { pub udid: String, pub name: String, pub device_type: String, pub runtime: String,
                       pub state: SimState, pub owner: SimOwner, pub companion: CompanionState,
                       pub control: SimControl, pub screen: Option<SimScreen>, pub since_ms: u64 }
pub enum SimState { Shutdown, Booting, Booted, ShuttingDown, Unavailable }
pub enum SimOwner { Malachite, External }
pub enum CompanionState { Absent, Starting, Ready, ViewOnly, Failed { message: String } }
pub struct SimScreen { pub width_pt: f64, pub height_pt: f64, pub density: f64, pub orientation: SimOrientation,
                       pub displays: Vec<SimDisplay>, pub appearance: Option<String>, pub foreground_app: Option<String> }
pub enum SimOrientation { Portrait, PortraitUpsideDown, LandscapeLeft, LandscapeRight }
pub struct SimDisplay { pub id: String, pub name: String, pub active: bool, pub width_px: u32, pub height_px: u32, pub density: f64 }
pub struct SimControl { pub holder: Option<SimActor>, pub since_ms: u64, pub lease_until_ms: u64 }
pub enum SimActor { Person, Agent { id: AgentId, name: String } }

// Frame art (6)
pub struct DeviceSpec { /* 6.3 */ }     pub struct FrameArt { /* 6.4 */ }

// Watching and input
pub struct SimWant { pub max_width_px: u32, pub fps_cap: Option<u32>, pub formats: Vec<StreamFormat> }   // StreamFormat: H264, Jpeg
pub struct SimWatching { pub ticket: String, pub socket: PathBuf, pub expires_ms: u64, pub format: StreamFormat }
pub enum SimInput {
    Pointer { phase: SimPhase, u: f64, v: f64, finger: u8 },        // SimPhase: Down, Move, Up
    Scroll  { u: f64, v: f64, dx: f64, dy: f64 },                   // points, device-scroll direction
    Pinch   { u: f64, v: f64, scale: f64, phase: SimPhase },
    Key     { usage: u32, down: bool },
    Text    { text: String },
    Button  { button: SimButton },                                  // Home Lock Side Siri ApplePay VolumeUp VolumeDown
}

// Everything the agent tools do, as typed calls (also used by `mlc sim` and the UI's quick actions)
pub enum SimCall {
    List { family: Option<DeviceFamily>, booted_only: bool, query: Option<String>, types: bool },
    Boot { device: Option<String>, create: bool, wait: bool },
    Shutdown { device: String },
    Screenshot { device: Option<String>, scale: Option<f64>, format: Option<ShotFormat>, attach: bool },
    Describe { device: Option<String>, scope: ElementScope, query: Option<String>, max: Option<u32>, frames: bool },
    Tap { device: Option<String>, target: TapTarget, count: u8, hold_ms: u32, describe_after: bool },
    Swipe { device: Option<String>, how: SwipeHow, duration_ms: u32, describe_after: bool },
    Type { device: Option<String>, text: String, target: Option<TapTarget>, clear: bool, submit: bool },
    Button { device: Option<String>, button: SimDeviceButton },     // includes RotateLeft RotateRight Shake
    OpenUrl { device: Option<String>, url: String },
    Launch { device: Option<String>, bundle_id: String, action: LaunchAction, args: Vec<String>, env: BTreeMap<String,String> },
    Install { device: Option<String>, app_path: String, launch: bool },
    Logs { device: Option<String>, app: Option<String>, since_secs: u32, level: LogLevel, contains: Option<String>, max: u32 },
    Status { device: Option<String> },
    Set { device: Option<String>, setting: SimSetting },            // Appearance, ContentSize, Orientation, Hinge, Location
}
pub struct SimOutcome { pub ok: bool, pub text: String, pub elements: Option<SimElements>, pub file: Option<PathBuf> }
pub struct SimElements { pub device: String, pub version: u64, pub width_pt: f64, pub height_pt: f64,
                         pub orientation: SimOrientation, pub app: Option<String>, pub total: u32, pub coverage: f32,
                         pub items: Vec<SimElement> }
pub struct SimElement { pub id: u32, pub kind: String, pub label: String, pub value: Option<String>,
                        pub identifier: Option<String>, pub frame: SimRect, pub enabled: bool, pub interactive: bool }
pub struct SimActivity { pub device: String, pub at_ms: u64, pub actor: SimActor, pub phase: SimActivityPhase,   // Started, Done, Failed
                         pub what: SimWhat, pub element: Option<SimElementBrief>, pub u: Option<f64>, pub v: Option<f64>,
                         pub u2: Option<f64>, pub v2: Option<f64>, pub note: String }
pub enum SimWhat { Tap, Swipe, Scroll, Type { chars: u32 }, Button(String), Launch(String), Install(String), OpenUrl,
                   Describe, Screenshot, Boot, Shutdown, Set(String) }
```

Requests (`snake_case` op names in the existing style) and what they answer:

| request | answers | notes |
|---|---|---|
| `SimDevices` | `Response::SimDevices(SimDevicesReply { toolchain, types, devices })` | also the "does this daemon know the simulator" probe; `types` carries the catalog with `DeviceSpec` for every type the machine has |
| `SimBoot { device: Option<String>, create: bool }` | `Response::SimDevice(SimDevice)` after the boot request is accepted (progress follows as `SimDeviceChanged` events) | person: no agent checks |
| `SimShutdown { device }` | `Response::SimDevice` | |
| `SimCreate { name, device_type, runtime: Option<String> }` | `Response::SimDevice` | |
| `SimErase { device, confirm: String }` | `Response::Ok` | `confirm` must equal the device name; refused for agents (they have no wire access to it) |
| `SimWatch { device, want: SimWant }` | `Response::SimWatching(SimWatching)` | refcount and media socket (3.4); closing the media connection ends the watch |
| `SimInput { device, input: SimInput }` | `Response::Ok` | person input; the answer returns when the event was handed to the control queue (not when the app reacted) |
| `SimCall { device: Option<String>, call: SimCall, actor: SimActor }` | `Response::SimOutcome(SimOutcome)` | the one entry point shared by agent tools (in process), `mlc sim ...` (`actor: Person`) and quick actions |
| `SimFrameArt { chrome: String }` | `Response::SimFrameArt(FrameArt)` | runs the importer once per chrome, answers cached paths |

Events: `SimDeviceChanged(SimDevice)`, `SimDeviceRemoved { udid }`, `SimToolchainChanged(SimToolchain)`,
`SimControlChanged { device, control }`, `SimActivity(SimActivity)`. `mlc-ui-state` turns these into entities; none
carries pixels.

New paths in `crates/mlc-protocol/src/paths.rs`: `sim_dir()` (`<data>/sim`), `sim_media_socket()`
(`<sim_dir>/media.sock`), `sim_cache_dir()` (`<sim_dir>/cache`).

### 4.2 Agent tools

Fifteen tools. Argument conventions shared by all:
`device` is optional (default: the one booted device; if several, the one the agent used last; if still ambiguous the
error lists them) and accepts a name, a unique name prefix or a UDID prefix (at least 4 characters). Results are short
plain text, one fact per line, never JSON dumps. Errors are results with `is_error` and an instruction ("... Run sim_boot
first."). Output of every tool is capped at 4000 characters (far below `MAX_TOOL_OUTPUT`, 30000 in
`crates/mlc-agent/src/tools.rs`).

| tool | arguments (JSON, in prose) | result |
|---|---|---|
| `sim_list` | `family?` "iphone", "ipad", "all"; `booted_only?` bool; `query?` text; `types?` bool (also list device types that could be created) | one line per device: `<name> | <udid8> | Booted/Shutdown | iOS 27.2 | held by @agent`. With `types`, a second block of up to 30 types the runtime supports |
| `sim_boot` | `device?` (name or type name; none: the default device, 3.9); `create?` bool, default true: make `Malachite <type>` if no device of that type exists; `wait?` bool, default true: until the first frame, at most 90 s | `Booted iPhone 18 Pro (307273B4) in 22 s. Screen 402x874 pt. Destination for xcodebuild: id=<udid>` |
| `sim_shutdown` | `device` | `Shut down ...`. Refused for devices the person booted |
| `sim_screenshot` | `device?`; `scale?` 0.1 to 1, default 0.35 (a 402 pt phone becomes about 420 px wide); `format?` "png" or "jpeg", default jpeg quality 0.7; `attach?` bool: also post it into the agent's room so the person sees it | `Saved /path/...jpeg (420x910, 38 KB). Look at it with your image viewer tool; prefer sim_describe.` Never inline pixels (4.4) |
| `sim_describe` | `device?`; `scope?` "interactive" (default) or "all"; `query?` text filter on label, value or id; `max?` rows, default 40, at most 200; `frames?` bool: include positions (default false) | the compact list (4.4) |
| `sim_tap` | exactly one target: `element` (number from the last `sim_describe`), `label` (text, fuzzy; exact with quotes), `id` (accessibility identifier), or `x` and `y` (device points); `count?` 1 to 3; `hold_ms?` for long press; `describe_after?` bool (return the new list: saves a call) | `Tapped Button "General" at (201,242).` (+ list if asked). Ambiguous label: `3 matches for "Done": [4] Button ..., ...; use element or id.` |
| `sim_swipe` | exactly one of `scroll` ("up", "down", "left", "right": the direction content moves to reveal more; `down` shows what is below), `direction` (the finger direction), or `from` and `to` (`{x,y}` points); `element?` to swipe inside it; `distance?` fraction of the screen, default 0.6; `duration_ms?`, default 350; `describe_after?` | `Scrolled down 0.6 of the screen.` |
| `sim_type` | `text` (at most 500 characters); `label?`/`element?`/`id?` to tap that field first; `clear?` bool (select all, delete); `submit?` bool (return) | `Typed 12 characters into TextField "Email".` Text is never echoed back, and never put in events |
| `sim_button` | `button`: "home", "lock", "side", "siri", "apple_pay", "volume_up", "volume_down", "rotate_left", "rotate_right", "shake" | `Pressed home.` |
| `sim_open_url` | `url` (http, https or an app scheme; whitespace and control characters refused) | `Opened https://... on iPhone 18 Pro.` |
| `sim_launch` | `bundle_id`; `action?` "launch" (default), "terminate", "restart", "state", "list" (installed apps, user apps first, at most 40); `args?` strings; `env?` map (passed as `SIMCTL_CHILD_*`) | `Launched com.example.App (pid 4821).` |
| `sim_install` | `app_path` (an `.app` directory inside the agent's working copy or target dir); `launch?` bool | `Installed MyApp (com.example.MyApp). Launched (pid 4890).` |
| `sim_logs` | `app?` bundle id or process name; `since?` "30s" (default) to "10m"; `level?` "error" (default), "warning", "info"; `contains?` text; `max?` lines, default 40 | deduplicated lines, errors first, each cut at 300 characters, with the count removed: `(12 duplicate lines hidden)`; via `simctl spawn <udid> log show` |
| `sim_status` | `device?` | one block: device, state, runtime, screen and orientation, foreground app, appearance, who holds it and since when, companion state, last 5 agent actions, last 5 person actions, `xcodebuild` destination and an example command, hints for what is missing |
| `sim_set` | `device?`; one of `appearance` ("light", "dark"), `text_size` (a content size category), `orientation` ("portrait", "portrait_upside_down", "landscape_left", "landscape_right"), `hinge` (0 to 180, Duo only), `location` (`{lat,lng}` or "clear") | `Appearance set to dark.` |

### 4.3 How they reach agents

* **Claude Code over MCP.** The MCP server (`crates/mlc-claude-code/src/mcp.rs`) is generic: `list_tools` asks the daemon
  (`Request::ListTools { agent }`) and `invoke_tool` sends `Request::InvokeTool { agent, name, input }`. So the tools
  appear as `mcp__malachite__sim_tap` and so on as soon as the daemon offers them. Needed: the names in
  `EXTERNAL_TOOLS` and `ALL_TOOLS` (`crates/mlc-agent/src/tools.rs`), and an offer rule like
  `web_offered` (same file): **sim tools are listed only when `AgentEnv::sim_tools()` says the toolchain exists** (macOS and
  Xcode found), so agents on a machine without Xcode never see them. `mcp__malachite__*` is allowed by
  `crates/mlc-daemon/src/authorize.rs`; the `ask` setting (3.7) is enforced inside the tool, not by the Claude Code
  permission prompt, so it works the same for both kinds of agent.
* **Chat-loop agents.** `crates/mlc-agent/src/tools/sim.rs` adds the definitions (`defs()`), the argument checks and the
  call `env.sim(ctx, call)`; `run_tool` (`tools.rs`) dispatches by name like `web::run`.
* **One implementation.** The tool code only parses and validates JSON into a `SimCall`; the daemon's `calls.rs` does
  everything else. `SimCall` is also what `mlc sim` sends, so the tools and the CLI cannot drift.
* **Prompt.** `crates/mlc-agent/prompts/sim.md` (about 25 lines: look with `sim_describe`, act by element, screenshot
  last, how to build and install, what to do when the person takes over) is included in the system prompt only when
  the sim tools are offered, in the stable prefix (providers.md section 9, point 1).

### 4.4 Guardrail presets, and what is cheap for models

* **Basic and High**: all 15 tools. **Moderate** (small and medium models): `sim_boot`, `sim_install`, `sim_launch`,
  `sim_status`, `sim_describe`, `sim_tap`, `sim_swipe`, `sim_type`, `sim_button` (9 of 15; no screenshot, no logs, no
  list, no set, no open_url: models that break things when free should not have the wide surface, and most cannot
  read images). The subset is a constant `SIM_TOOLS_MODERATE` next to `CORE_TOOLS` in
  `crates/mlc-agent/src/guard.rs` and a clause in `tools_for` (same file), because `tools_for` drops any name in
  `ALL_TOOLS` that no list keeps. For Claude Code agents the same subset becomes `--disallowedTools` entries
  (`mcp__malachite__sim_*`) when the preset is Moderate (providers.md 7.2). `@chordinator` gets none of them
  (`COORDINATOR_OFFERED`, `crates/mlc-agent/src/tools/coordinator.rs`). Moderate also forces `describe_after: true` on tap,
  swipe and type (one fewer round trip per step for a model that forgets to look).
* **Cheap by construction**: `sim_describe` prints one line per element,
  `[7] Button "General" (28,220 346x44)` or without the frame (`frames: false` is the default: `[7] Button "General"
  >` plus a trailing `>` for scrollable containers), about 12 to 20 tokens a row; the header is one line (`iPhone 18
  Pro | iOS 27.2 | 402x874 pt portrait | app com.apple.Preferences | 9 of 41 elements shown`); the default scope is
  interactive elements plus the visible static text that is a title (navigation bar, section headers); the default
  cap is 40 rows and the footer says how to see more. Typical result: 400 to 900 characters. Screenshots are
  opt-in, saved to a file and downscaled (default 0.35 scale and JPEG: roughly the skill's "quarter" preset, which it
  measures at about 800 tokens); the tool text steers models to `sim_describe` first. No tool returns base64.
  Duplicate log lines are collapsed.
* **Images over the contract**: `ToolOutput` (`crates/mlc-protocol/src/model.rs`) is text only. Returning an image
  block over MCP would need an additive `images` field plus provider support in each backend; **not in v1** (section 8,
  decision 6). An agent that wants to see the picture reads the saved file: Claude Code with its own `Read`, a chat agent
  with `read_file`, which hands a picture to a model that can see (`docs/specs/capabilities.md` §5).

## 5. The widget

### 5.1 Layout

*What is built differs from this drawing in one thing: there is no toolbar. The device and its state are said in the pane
header, Home and Boot (or Lock) are its two buttons, and its one menu has the devices, "Shut down" and "Look for devices again"
(`Widget::controls`).*

Kind `simulator`, title "Simulator", icon: a Phosphor device glyph (`icons::DEVICE_MOBILE`; `crates/mlc-ui-theme/src/icons.rs`
has none yet; the code point is looked up in the Phosphor font, not guessed). `KindTraits`
(`crates/mlc-ui-workspace/src/widget.rs`): `min_size (300, 460)`, not frameless, not a tool, `keywords "ios iphone
ipad xcode simulator device xcodebuild"`. Saved state: `{"device": "<udid>"|null (follow the active device), "overlay":
bool, "fit": "fit"|"actual"}`; everything else is rebuilt.

```
┌─ Simulator ─ [iPhone 18 Pro ▾] [⏻] [⟲] [⌂] [🔒] [🔊] [📷] [◐] [⌖] [●] ───────── tab strip + toolbar (Widget::toolbar) ┐
│                                                                                                                  │
│   (banner, only while an agent holds it)      [ @worker is controlling the simulator ]   [Take over]              │
│                                                                                                                  │
│                ╭──────────────────────╮    side buttons stick out of the bezel and are clickable                │
│                │  ·  camera island  · │                                                                          │
│                │                      │                                                                          │
│                │      live screen     │    painted: bezel art (composite, or 9 slices, or procedural),           │
│                │   (frame, masked)    │    then the frame clipped by the mask, then the sensor bar, then overlays │
│                │                      │                                                                          │
│                ╰──────────────────────╯                                                                          │
│  Booted · iOS 27.2 · 402×874 pt · Tapped "General"                                          ← one quiet status line │
└──────────────────────────────────────────────────────────────────────────────────────────────────────────────────┘
```

* The device is drawn at the largest size that fits the pane (`object-fit: contain`), centered, with padding for
  the protruding buttons (the chrome's `padding` and `devicePadding`). `fit` = scale to the pane; `actual` = 1 device
  point per logical pixel when it fits (double-click on the bezel toggles). The pane's background is the theme's, no
  frosted blur.
* The dock cannot lock a pane to an aspect ratio and knows no preferred size, only a minimum: the widget fits the device into
  whatever rectangle it gets. It must not be `keep_alive`: "hidden means free" (3.4) needs the dock to drop it.
* In a narrow header the dock drops the arrows first and the widget's whole toolbar second (`widgets.md` §3.4.1.1), so the
  device picker and the power button must also be reachable in the widget itself.
* The toolbar lives in the header through `Widget::toolbar()`: a single compact row of icon
  buttons with tooltips and live key labels. When the pane is narrow, the trailing buttons fold into a "..." menu
  in this order of disappearance: record, elements overlay, appearance, camera, volume, side, home, rotate. Device
  picker, boot/shutdown stay visible down to the minimum width.
* Buttons: **device picker** (5.2); **power** (boots, or shuts down with the device name in the tooltip; a shut-down
  device never asks, a booted one asks nothing either since the state is cheap to restore, but an `External` device
  asks "The person booted this one, shut it down?"); **rotate** (left on click, right with Option); **home**;
  **lock/side** (the chrome's name for the device: power); **volume** (a small popup with up and down; or the two
  chrome buttons); **screenshot** (copies to the clipboard and saves to Downloads with a toast); **appearance**
  (light/dark toggle; long press: text size); **elements overlay**; **record**. The Duo adds a hinge slider popover.
  The physical buttons are also drawn and clickable on the bezel from the chrome's `inputs` (a press animates to the
  `imageDown` art).
* Keyboard-friendly: every control has a role, a label, and a focus ring (kit components do); the picker opens with
  Enter, Escape closes it.

### 5.2 Device picker

A popover (kit `Menu`/`Select` pattern, type-ahead): section **Running** (booted devices: name, runtime, owner chip
"Malachite" or "Xcode"), section **Devices** (installed, shut down), section **New device** (device types the newest
runtime supports, grouped iPhone, iPad, Other; typing filters; picking one creates and boots it as `Malachite <type>`),
and at the bottom "Show older device types" (the ones Xcode lists that the runtime does not support are shown disabled
with the reason "needs iOS 26"). Row actions on hover: Boot, Shut down; "Erase..." and "Delete..." sit in an
overflow menu and open the person-only confirmation. The Duo row shows its own runtime. The list is sorted newest
first within each group; names are the Xcode names. Empty search shows "No match".

### 5.3 Empty and error states (one clear action each)

All are full-widget panels (icon, one line of what, one line of why, **one** primary button, one quiet link at most).

| state | detected by | text | action |
|---|---|---|---|
| Daemon not on macOS | `SimDevices` answers "unsupported request" | on a system that is not macOS the app has no such widget (0.1); a Mac app talking to such a daemon says "This daemon cannot run the simulator." | none |
| Daemon too old | `SimDevices` answers "unsupported request" | "This Malachite is older than the simulator widget." | **Update** (opens the existing updates page) |
| No Xcode | `xcode-select -p` fails or no `Xcode.app` | "Xcode is not installed. The simulator comes with it." | **Open the App Store** (`macappstore://` link) |
| No iOS runtime | no iOS runtime in `simctl list runtimes` | "Xcode has no iOS simulator runtime." | **Copy** `xcodebuild -downloadPlatform iOS` |
| No device chosen | no device selected, none booted | "No simulator running." | **Boot iPhone 18 Pro** (the default device, 3.9; the name is read from the data) |
| Booting | state `Booting` | "Starting iPhone 18 Pro..." with elapsed seconds and the three steps (boot, connect, first frame) | none (a quiet **Cancel**) |
| Boot failed | `simctl boot` non-zero | "iPhone 18 Pro would not start." plus the first line of simctl's message | **Try again**; link **Copy details** |
| Companion missing | `CompanionState::Absent` | the live screen is shown (view only, 2 to 3 per second) with a top strip: "View only. To touch the device, install the idb companion." | **Copy install command** (`brew install facebook/fb/idb-companion`; Malachite never runs Homebrew) |
| Companion crashed | `Failed` | the last frame dimmed + "Lost the connection to the device." | **Reconnect** (also automatic, three tries 1, 2, 4 s) |
| Shut down elsewhere | state became `Shutdown` while watched | "iPhone 18 Pro was shut down." | **Boot** |
| Stream ended | media `Status{ended}` | last frame dimmed + chip | **Reconnect** |
| Hidden / paused | window `Hidden` | last frame dimmed + "Paused" chip | none (resumes by itself) |
| Taken over | agent call aborted | chip "You took over" for 1.5 s | none |
| Input failed | `SimInput` error | toast "The touch did not reach the device: <reason>" (rate-limited to one per 5 s) | none |

Errors never show a stack or a path unless the person opens "Copy details".

### 5.4 Keyboard focus rules

* The device receives keys only while the screen area has focus: a click on the screen focuses it (ring around the
  device, toolbar chip "Keyboard: device"); focus leaves on a click elsewhere, Tab (when not captured), the picker
  opening, or `Control+Escape`.
* While captured, everything the device understands is forwarded, including Escape, Tab and the arrows; the app's
  own shortcuts keep working because chords with Command are **not** forwarded (Command+K, +T, +W, +Q, +comma stay
  Malachite's); Command+V pastes the Mac clipboard into the device (`simctl pbcopy`, then the paste chord), Command+C
  is not forwarded (v1). A device-side Command chord is available from the toolbar's "Keys" menu (Command+A, +Z, +C,
  +V, Home, Siri, App Switcher).
* IME and dead keys: the widget uses the platform text input path to get final characters, then sends `HIDText`; it
  never forwards while an IME composes (same rule as the composer, `docs/ARCHITECTURE.md`, mlc-ui-chat 145).
* A secure field on the device shows dots; the widget does nothing special; typed text is never logged or evented.

### 5.5 What the person sees while an agent drives

* A **banner** (capsule above the device, agent colour from `color_for(name)` and its avatar): "@name is controlling the
  simulator", with **Take over**, visible from the first action until 3 seconds after the last, then fading.
* A **ripple** at each tap point (a ring growing over 450 ms, the agent's colour), a trail for swipes, an "I-beam"
  pulse and "typing 12 characters" near the keyboard for `sim_type`.
* The **target element** outlined for 800 ms with a chip naming it (`Button "General"`), when the action resolved an
  element.
* A faint **glow** on the device frame in the agent's colour while it holds the device.
* The **footer line** says what just happened in words ("@worker tapped Button "General"") and an **Activity** popover
  (click the footer) lists the last 20 actions of agents and of the person with times.
* Anything the person touches takes over immediately; the banner turns into "You are in control" for 1.5 s. The
  agent is told (3.7).
* The person's own taps get a ripple too, in the theme's neutral colour, so a recording or a review shows both.

### 5.6 Performance targets

These are targets, not measurements. Daemon-side stamps: `pts_us` on each media unit (arrival at the daemon) and the widget's present time
give "relay plus decode plus paint"; input-to-pixels is measured by timing `SimInput Up` to the first frame after it
with the fake scene and on the real device.

| quantity | target |
|---|---|
| companion frame to pixels in the widget (p50 / p95) | 40 ms / 100 ms with H.264 on an M-series Mac; 60 ms / 150 ms with JPEG |
| tap in the widget to a visible response on the device (p50) | 100 ms (HID dispatch is a few ms; the rest is the app) |
| UI main-thread work per frame | under 1 ms (decode is off-thread) |
| UI process CPU, static screen | under 1 percent of a core (no frames arrive; no timer runs) |
| UI process CPU, scrolling at 60 fps | under 15 percent (H.264), under 30 percent (JPEG) |
| daemon CPU, static / streaming | under 1 percent / under 8 percent (no decode, byte copies only) |
| memory, UI per watched device | under 60 MB (at most 4 pixel buffers or 2 images alive) |
| memory, daemon per device | under 8 MB relay queues plus at most 4 MiB GOP cache |
| stream stop after the last watcher left | 1.5 s grace, then immediately |
| widget open to "waiting" panel on a booted device | under 300 ms, then the first frame as soon as one exists |

### 5.7 Mock

`malachite --mock` shows a fake iPhone 18 Pro (and an iPad) whose "screen" is a generated test pattern with a moving
bar, a label grid as elements, and scripted agent activity (a ripple every few seconds), so every visual in section 5
can be built and reviewed offscreen with `HeadlessAppContext` (memory: no screen capture). The same generator is the
fake companion's scene (package F1), so the UI and the daemon share one picture.

## 6. Device frames: every device gets its full shape

### 6.1 The two sources, and the order

1. **Apple's chrome from the person's own Xcode** (looks best; a second step, 6.3): bezel art, side buttons, mask, camera bar. Found at
   `/Library/Developer/DeviceKit/Chrome/<chrome id suffix>.devicechrome` (`com.apple.dt.devicekit.chrome.phone11` ->
   `phone11.devicechrome`) and `/Library/Developer/DeviceKit/FramebufferMasks/<uuid>.pdf` (2.5). The importer looks
   there first. If a chrome or mask is missing, damaged or fails validation, that device falls back to 2.
2. **A procedural frame** drawn by the widget from numbers (6.3, 6.5). It exists for: machines without those
   directories, devices Xcode adds later whose chrome id the importer cannot read, tests, and the mock. It is
   deliberately a little plainer, never broken.

### 6.2 The importer pipeline (`mlc-sim::chrome`, macOS only)

Input: a chrome id and (when present) a framebuffer mask uuid and sensor bar name (all from the device's
`DeviceSpec`, which comes from `devices.json` or from the live plists, 6.6).

1. Read `chrome.json` and `Contents/version.plist` (`BuildVersion`). **Validate**: every file named in `images` and in
   `inputs[].image|imageDown` exists, is a PDF (`%PDF-` magic) and under 512 KiB; `sizing` and `padding` are numbers
   between 0 and 200; at most 12 inputs. Anything off: the chrome is rejected (error recorded, procedural fallback).
   The importer never executes anything and never follows a path outside the chrome bundle.
2. **Render each PDF once** to a PNG at 3x its point size, with CoreGraphics (`CGPDFDocument`, page 1,
   `CGContextDrawPDFPage`, RGBA, premultiplied; through `objc2-core-graphics`), so art is vector-sharp at any size the
   widget shows. If CoreGraphics is unavailable the importer shells out to `sips -s format png` (verified to work on
   this machine; 1x only, then it asks for 3x with `sips --resampleHeightWidth`). The mask is rendered at the
   device's pixel size.
3. **Four orientations**: the composite or the nine slices, the mask and the sensor bar are rendered for portrait
   and rotated 90, 180 and 270 degrees (when the device supports them: phones no 180) so the painter never rotates a
   bitmap (GPUI's image primitive is not assumed to rotate).
4. **Cache**: `paths::sim_cache_dir()/chrome/<chrome id>-<buildkey>/...` where `buildkey` = first 12 hex of
   SHA-256 over `chrome.json` bytes, `BuildVersion` and the importer version; written to a temp directory and renamed
   (atomic, a crashed run leaves nothing half-written); total cache over 200 MB is refused and cleared (it is a few MB
   in practice: `PhoneComposite` rendered at 3x is a 20 KB PNG at 1x, measured with `sips`).
5. **Answer** a `FrameArt` (6.4) with absolute paths into the cache. The widget decodes the PNGs itself (in the
   background, with GPUI's `ImageDecoder`, as the chat attachment code does) and releases them when it is dropped.

Geometry derived by the importer (documented because three packages depend on it):

* `screen_pt` = the device's display size in points (`DeviceSpec.screen`).
* If the chrome has a **composite**: `outer = composite size in points`; the bezel on each side is
  `(outer - screen)` split in the ratio of `sizing` (left:right, top:bottom). Checked here: `phone11` 436 x 908 pt
  with sizing 18/18/18/18 and screen 402 x 874 gives 17 per side, and `phone15` 514 x 706 with sizing 26/22/14/14 and
  screen 466 x 678 gives exactly 26/22/14/14. Without a composite (all tablets and the oldest phones): `outer = screen
  + sizing` per side (so `tablet5`, iPad Pro 13-inch: 1032 x 1376 pt screen, 46 per side, 1124 x 1468 pt). **This
  second rule is not cross-checked here** (no composite to compare with); the integrator checks it by rendering the nine
  slices at their computed positions offscreen and looking at the result.
* Buttons (`inputs[]`): `anchor` names the edge; `offsets.normal.{x,y}` are in points from that edge of `outer`
  (negative x for a right anchor, negative y for a bottom anchor; for left and right anchors y runs from the top;
  for top and bottom anchors x runs from the left), `align: leading` means the offset locates the leading edge of the
  button art. `onTop: false` buttons are drawn **under** the bezel so only the protruding part shows; `rollover` is the
  offset while hovered or pressed (the art slides toward the body), `imageDown` replaces `image` while pressed.
* The total widget art area is `outer` plus `padding` (the margin for protruding buttons), `devicePadding {top, left,
  bottom, right}` says on which side the extra margin goes.
* Layers, bottom to top: buttons with `onTop:false`; the **composite or the slices** (bezel and black interior); the
  **frame**, clipped by the **framebuffer mask** (alpha 0 in the rounded corners, 255 elsewhere); the **sensor bar**
  (the camera island or notch artwork, a PDF named by `sensorBarImage`, centered at the top of the screen, drawn over
  the frame); buttons with `onTop:true`.
* The Duo: Xcode has only a placeholder for both displays, so the importer must refuse `phone14` and `phone15` and the drawn
  frame is used. Which display is shown follows the one the stream reports active.

### 6.3 `crates/mlc-sim/data/devices.json`

This file exists. `crates/mlc-sim/data/README.md` describes every field and how each number was measured; it is the authority.
In short, per device: `id`, `name`, `family` (`iphone` or `ipad`), `model_identifier`, `min_runtime`, `screen` (points, pixels, scale,
ppi, mm), `corner_radii_pt`, `cutout` (`none`, `notch` or `island`), `chrome_id`, `bezel`, `device` (size of the body),
`device_corner_radius_pt`, `frame_rim_pt`, `colors`, `home_button`, `buttons` (side, kind, offset, length, how far they stand out),
`native_rotation_deg`, and for the Duo `foldable` and `inner_displays`. `confidence` says for each group whether it was
measured, derived or estimated. Units are points, origin top left, portrait.

```sh
python3 script/gen-devices.py --only "iPhone 17 Pro"        # print matching entries, write nothing
```

What the design below needs and the file does not have: the HID usage codes of the buttons, the name of the framebuffer mask
and of the sensor bar image, and the list of allowed orientations. The loader adds them, or the generator is extended (fields
are only added, never changed). There is no family `foldable`: use the field `foldable`.

**Two ways to draw a frame.** The README expects a frame drawn from these numbers and says the widget never reads Xcode.
Sections 6.1 and 6.2 want Apple's artwork from the person's own Xcode first. Build the drawn frame first (6.5): its data
exists, it works for every device, and the Duo has nothing else. The importer (6.2) is a possible second step (section 8.3, 2).

### 6.4 `FrameArt` (what the importer answers, what the widget consumes)

```rust
pub struct FrameArt { pub chrome: String, pub outer_pt: (f64, f64), pub screen_pt: SimRect, pub corner_radius_pt: f64,
                      pub padding_pt: [f64; 4], pub orientations: Vec<OrientedArt>, pub buttons: Vec<FrameButton>, pub origin: ArtOrigin }
pub struct OrientedArt { pub orientation: SimOrientation, pub outer_pt: (f64, f64), pub screen_pt: SimRect,
                         pub composite: Option<PathBuf>, pub slices: Option<Slices>, pub mask: Option<PathBuf>,
                         pub sensor_bar: Option<(PathBuf, SimRect)>, pub buttons: Vec<FrameButtonArt> }
pub struct Slices { pub top_left: PathBuf, pub top: PathBuf, pub top_right: PathBuf, pub left: PathBuf, pub right: PathBuf,
                    pub bottom_left: PathBuf, pub bottom: PathBuf, pub bottom_right: PathBuf, pub corner_pt: f64, pub inset_pt: [f64; 4] }
pub struct FrameButton { pub name: String, pub kind: String, pub accessibility_title: String, pub idb: Option<SimButton>,
                         pub supported: bool }
pub struct FrameButtonArt { pub name: String, pub rect_pt: SimRect, pub image: PathBuf, pub image_down: Option<PathBuf>,
                            pub rollover_dx_dy: (f64, f64), pub on_top: bool }
pub enum ArtOrigin { Xcode, Procedural }
```

For `Procedural`, the path fields are `None` and the widget draws from `screen_pt`, `corner_radius_pt`, the spec's `frame`
numbers (sent in `DeviceSpec`) and `buttons`.

### 6.5 The procedural frame (fallback, `mlc-ui-sim::frame`)

Drawn with GPUI quads and paths only, from `DeviceSpec.frame`: an outer rounded rectangle of
`screen + bezel` with radius `outer_radius_pt`, fill by `finish` (a dark graphite `#1c1c1e` default, 1 pt inner
highlight line one step lighter), an inner screen rectangle with `screen.corner_radii_pt` (the frame is clipped to it),
the camera cut-out by `cutout.kind` (island: a black pill `w x h` at `y`; notch: the classic shape; punch: a dot; pill
for the Air-style; home_button: a circle at the bottom, plus a speaker slot on top; for iPads a small camera dot centered
on the edge the camera is on), and the side buttons as rounded rectangles protruding 2 pt at `edge`, `offset_pt`,
`length_pt`. Pressed buttons shift 2 pt inward. Rotation re-lays the same numbers (edges rotate with the device).
It must look intentional at every pane size from the minimum (300 x 460) up, and **every device in `devices.json` must
render without panic** (test, 6.6).

### 6.6 Every device, including the ones Xcode adds next

At run time the service builds the catalog as: `devices.json` rows (fast, no disk) merged with the **live plists** of
every device type `simctl list -j devicetypes` returns (`bundlePath/Contents/Resources/profile.plist` and
`capabilities.plist`, read with the `plist` crate, bounded: 1 MiB each). A type in `simctl` but not in `devices.json`
gets a `DeviceSpec` derived from its plists (`chromeIdentifier`, `framebufferMask`, `sensorBarImage`, the primary
display's size, scale, corner radii, `idiom`) and a family default for `frame` (phone, tablet by `idiom` and size; the
Duo and anything with more than one integrated display is `foldable`); with a readable chrome it renders from Xcode's
art, otherwise procedurally. So a device that did not exist when this was written still gets a full shape.
Acceptance (package D2): for every device type of the machine, `catalog::spec(type)` returns a spec with a positive
`screen`, a chrome id present in `/Library/Developer/DeviceKit/Chrome` or the procedural flag, and `frame` numbers; the
test runs on any machine against the committed table, and (ignored, macOS with Xcode) against the live data.

## 7. Work packages for the build phase

Every package has **one role** and owns the files listed; nothing else may be edited (rule 1 of section 9). Files never
overlap. Frozen once Phase 0 is done: `crates/mlc-protocol` (one person changes it, only by adding), every
`Cargo.toml`, `Cargo.lock`, the trait files of Phase 0, this document.

### 7.1 Phase 0 (first: contracts and stubs)

One person does this, because every package builds against it. Each file is created with compiling stubs
(stubs return `Err("not implemented yet")` or empty values; no `todo!()`), so packages start in parallel.

| id | what |
|---|---|
| P0 | `crates/mlc-protocol/src/sim.rs` (all of 4.1 with serde round-trip tests and old-daemon decode tests, plus the media header codec `mlc_protocol::sim::media`), `lib.rs`, `rpc.rs` (variants and `Event::category` arms), `paths.rs` (`sim_dir`, `sim_media_socket`, `sim_cache_dir`); root `Cargo.toml` (members `mlc-sim`, `mlc-ui-sim`; `[workspace.dependencies]` `tonic` (default-features off, `channel`), `tonic-prost`, `prost`, `plist`, `objc2-core-graphics`, `objc2-video-toolbox`, `objc2-core-media`); crate skeletons `crates/mlc-sim` (Cargo.toml, `lib.rs`, `traits.rs`: `Simctl`, `CompanionApi`, `VideoSource`, `CompanionLauncher`, and empty files for every module listed in 3.2) and `crates/mlc-ui-sim` (Cargo.toml, `lib.rs` with `init(cx)` and the module list); hook lines: `mlc-daemon` (`Core.sim`, `handlers.rs` dispatch, `env.rs` `sim()`), `mlc-agent` (`ALL_TOOLS`, `EXTERNAL_TOOLS`, `SIM_TOOLS`, `SIM_TOOLS_MODERATE` in `guard.rs`, `AgentEnv::sim_tools()` and `AgentEnv::sim()` defaulted, the include of `prompts/sim.md`), `mlc-client` (`sim` module declaration), `mlc-cli` (the `sim` subcommand declaration), `mlc-ui-state` (module declarations), `mlc-ui-app` (`app/sim.rs` declaration and `init` call). Unit tests: porcelain terms (the CLI help and the request names), serde, `Event::category`. |
| P0b | `crates/mlc-sim/proto/idb.proto` (vendored, with its MIT header kept) and `crates/mlc-sim/LICENSE-idb`; `crates/mlc-sim/src/idb/proto.rs`: hand-written `prost` messages and the `CompanionService` method paths for what 3.1 (2) uses (describe, video_stream, hid, accessibility_info, accessibility_action, screenshot, set_orientation, get_orientation, hinge, launch, terminate, list_apps, install, open_url, log, lock_screen, focus, connect and their messages). Test `proto_matches_vendored`: every field number and name in `proto.rs` is checked against the text of the vendored `.proto`; test `describe_fixture`: the 172 bytes captured in 2.2 decode to udid, name, state, 1206x2622, density 3, 402x874 pt. |

### 7.2 Phase 1 packages

"Sim?" says whether proving the package needs a real simulator (**live**) or not (**no sim**: unit tests, or the fake
from F1). F1 is the only package that other packages' tests wait for; everything else compiles against Phase 0.

| id | role | owns | sim? |
|---|---|---|---|
| D1 | device table generator: **done** (6.3) | `script/gen-devices.py`, `crates/mlc-sim/data/devices.json` | no sim (reads local plists) |
| D2 | catalog loader and live derivation | `crates/mlc-sim/src/catalog.rs` | no sim; ignored live test over the machine's types |
| H1 | `simctl` wrapper and companion process supervision | `crates/mlc-sim/src/simctl.rs`, `crates/mlc-sim/src/companion.rs` | parsing: no sim; boot/launch/io: live |
| C1 | companion control client (everything but video) | `crates/mlc-sim/src/idb/client.rs` | fake + live |
| C2 | video client and framing | `crates/mlc-sim/src/idb/video.rs`, `crates/mlc-sim/src/stream.rs` | framing: no sim; stream: fake + live |
| E1 | accessibility JSON to elements, filters, text format | `crates/mlc-sim/src/elements.rs` | no sim (real fixture added by the integrator) |
| CH1 | chrome importer | `crates/mlc-sim/src/chrome.rs` | synthetic bundles: no sim; real chrome: macOS with Xcode, no booted device |
| F1 | fakes and scripted scenes | `crates/mlc-sim/src/fake/` (`mod.rs`, `companion.rs`, `simctl.rs`, `scene.rs`), `crates/mlc-sim/tests/fake_wire.rs` | no sim |
| N1 | daemon sessions: registry, boot/shutdown/create, companion lifecycle, polling, events | `crates/mlc-daemon/src/sim/sessions.rs` | fake; live via Z1 |
| N2 | daemon media relay | `crates/mlc-daemon/src/sim/media.rs` | fake |
| N3 | daemon control and input | `crates/mlc-daemon/src/sim/control.rs`, `crates/mlc-daemon/src/sim/input.rs` | fake |
| N4 | daemon calls (the 15 tools), request handlers, agent env glue, settings | `crates/mlc-daemon/src/sim/calls.rs`, `crates/mlc-daemon/src/sim/handlers.rs`, `crates/mlc-daemon/src/sim/env.rs`, `crates/mlc-daemon/tests/sim_fake.rs` | fake |
| A1 | agent tools | `crates/mlc-agent/src/tools/sim.rs`, `crates/mlc-agent/prompts/sim.md` | no sim |
| CL1 | client helpers and `mlc sim` | `crates/mlc-client/src/sim.rs`, `crates/mlc-cli/src/sim.rs`, `crates/mlc-cli/tests/sim_cli.rs` | fake daemon; live via Z1 |
| U1 | UI state and mock | `crates/mlc-ui-state/src/sim.rs`, `crates/mlc-ui-state/src/mock/sim.rs` | no sim |
| U2 | geometry, art loading and the frame painter | `crates/mlc-ui-sim/src/geometry.rs`, `art.rs`, `frame.rs` | no sim (offscreen render) |
| U3 | media client, JPEG decode, present, hidden stops | `crates/mlc-ui-sim/src/media.rs`, `decode_jpeg.rs`, `present.rs` | fake |
| U4 | H.264 decode with VideoToolbox | `crates/mlc-ui-sim/src/decode_h264.rs` | encodes its own test video with VideoToolbox: no sim; real stream: live |
| U5 | pointer, scroll, pinch and keyboard mapping | `crates/mlc-ui-sim/src/input.rs`, `keys.rs` | no sim |
| U6 | toolbar, picker, empty and error states | `crates/mlc-ui-sim/src/toolbar.rs`, `picker.rs`, `states.rs` (+ the icon constant in `mlc-ui-theme` only if missing: one `icons.rs` line, asked for in advance) | no sim |
| U7 | the widget shell and the overlays | `crates/mlc-ui-sim/src/widget.rs`, `overlay.rs` | no sim |
| U8 | app integration | `crates/mlc-ui-app/src/app/sim.rs`, the Simulator section in `crates/mlc-ui-app/src/app/settings/sim.rs` | no sim |
| Z1 | integrate: build, clippy, tests, live proof (7.4) | anything, last | **live** |
| Z2 | docs | `docs/ARCHITECTURE.md`, `docs/DECISIONS.md`, `README.md`, `CLAUDE.md`, this file | no sim |

### 7.3 Acceptance criteria

**P0 / P0b**: `cargo check --workspace` passes; every new type round-trips through serde; a request or event from this
design decodes as "unsupported" (not a crash) on a build without it; `porcelain_terms` passes; `proto_matches_vendored`
and `describe_fixture` pass; no `.pdf` or chrome PNG anywhere in the tree; the vendored proto keeps its copyright
header and `LICENSE-idb` is the MIT text.

**D1** (done): 90 phone and tablet types; the Duo has 2 displays; `--check` says whether the file fits this machine's Xcode.

**D2**: loads the committed table; unknown fields ignored; a type missing from the table is derived from fixture plists
(synthetic ones in the test) with a family default; lookup by device type id, name and model identifier; the
all-device test (6.6) passes; the live ignored test passes on this machine against all 133 bundles (watch types are
skipped).

**H1**: `RealSimctl` implements `Simctl` with a timeout on every call (default 30 s, boot 120 s, install 300 s) and
kills the process group on timeout; parses `list -j devicetypes|runtimes|devices` from captured fixtures (this
machine's real output is checked in: names and UDIDs are not secrets, but trim `dataPath` and `logPath` fields); every
spawn is tagged (`tag_env_here`), in its own process group and reported (`report_spawn`); no shell is involved
(argument vector only, UDIDs and bundle ids validated against `^[A-Za-z0-9._-]{1,128}$` before use). Companion:
binary discovery order of 3.9; start on a given socket path with the 104-byte fallback; readiness = a `describe`
answered through `CompanionApi` within 10 s, otherwise kill and error; stop sequence SIGTERM, 3 s, SIGKILL; log capped
at 2 MiB; never leaves a process (a test starts a fake binary script that sleeps and checks it is gone after `drop`
and after `stop`). Live: `simctl list` equals what the integrator sees; boot and shutdown of a device **created by the
test** (`malachite-test-<pid>`), deleted afterwards, and only when `MLC_SIM_LIVE=1`.

**C1**: implements `CompanionApi` over `tonic::client::Grpc` with a UDS connector (`tower::service_fn` +
`hyper_util::rt::TokioIo`, no TCP anywhere), `describe`, `screenshot` (with `fit` and format), `hid` (a client stream
that stays open: `open_hid()` returns a handle with `down(x,y)`, `up(x,y)`, `button`, `key`, `text`, `swipe`, `close`),
`accessibility_info`, `set_orientation`, `get_orientation`, hinge, `open_url`, `lock_screen`, `launch`/`terminate`/
`list_apps`, `log`. Deadline on every unary call (10 s default). Maps `tonic::Status` to errors with the status message;
`UNIMPLEMENTED` is a distinct error (older companion). Tested with F1's fake over a real UDS: wire shapes of every call,
HID order (DOWN, DOWN, UP stays in order), cancel on drop, a server that closes mid-stream, a huge or garbled reply (size
cap 16 MiB, never a panic). Live: describe, a screenshot, a tap on a booted device.

**C2**: `video_stream(start)` returns a `VideoSource` whose `next()` yields whole units (`Unit::H264Config`, `H264Unit {
keyframe }`, `Jpeg`) from the companion's chunks; Annex-B splitting is correct for 3- and 4-byte start codes, for NALs
split across chunks, for multiple NALs per chunk, for a missing access unit delimiter (units end when the next VCL NAL
of a new picture starts), and bounded (a unit over 8 MiB is an error); MINICAP header parsed once, unit lengths bounded;
GOP cache keeps SPS/PPS and the units since the last IDR, never over 4 MiB; drop policy of 3.4 implemented as a
`WatcherQueue` type with unit tests (JPEG drops oldest; H.264 drops until the next IDR and sets the discontinuity flag);
stopping sends `Stop` and waits for the stream to end (a dropped `VideoSource` does the same). Fuzz-style tests on the
splitter (random chunking of a synthetic stream gives the same units). Live: a stream of a booted device produces a
keyframe within 3 s and the sizes in `Format` match `describe`.

**E1**: parses real-shaped idb JSON (nested and flat; fields in 2.4) into `SimElement`s, drops zero-size, off-screen and
duplicate-frame containers, ranks leaves above containers sharing a label, assigns stable ids, filters (`scope`,
`query`), renders the text format of 4.4 (golden tests, including the truncation footer and the coverage line),
resolves `label` and `id` targets with the skill's rules (exact match wins, then prefix, then substring; ambiguous
results list candidates), computes tap points (center of the frame, clamped to the screen, nudged away from an
overlapping element on top if the list says so), never panics on hostile JSON (depth 12, 5000 nodes, strings cut at
200 characters). A real captured sample from a booted device is added by Z1 (`tests/fixtures/`, text only; check it has
no personal data).

**CH1**: implements 6.2: validation rejects every bad case in a table test (missing file, non-PDF, oversize, absurd
numbers, path escape `../`), cache is atomic and keyed (`buildkey` changes with `BuildVersion`), outputs `FrameArt`
for composite and slice-only chromes and the four orientations, **never writes outside the cache**, sets
`origin = Procedural` with a reason on any failure. Tests use synthetic chrome bundles whose PDFs are generated in the
test (a few hundred bytes of hand-written PDF), never Apple's. An ignored test, run by Z1 on this machine, imports all
20 chromes and the 32 masks and checks (a) the composite-derived bezels equal `sizing` within 3 pt for `phone10` to
`phone15`, (b) PNG sizes, (c) the result is under 20 MB.

**F1**: `FakeCompanion` is an in-process tonic server (dev-dependency feature `server`) on a temp UDS implementing the
RPCs of C1/C2 against a `Scene` (a generated test pattern, a list of elements, a mutable orientation): `describe`
reports the scene's size, `video_stream` produces **real** MINICAP/JPEG frames (encoded in the test with the `image`
crate already in the tree) and a synthetic Annex-B stream (a fixed pair of SPS/PPS and a few NAL byte strings: enough
for framing and relay tests; the VideoToolbox decode test of U4 makes its own real stream), `hid` records every event
and applies taps to the scene (tapping an element changes the scene), `accessibility_info` returns JSON in the real
shape, `screenshot` returns a PNG of the scene. Fault injection: delay, drop, close mid-stream, `UNIMPLEMENTED`.
`FakeSimctl` implements `Simctl` over an in-memory device set (boot takes a configurable time, shutdown, create,
erase, install records the path, launch returns a pid). `FakeLauncher` implements `CompanionLauncher` by starting a
`FakeCompanion`. Test `fake_wire`: C1 and C2's real clients against the fake, end to end. No network, no process.

**N1**: `SimService` (in `Core`) with injected `Simctl` and `CompanionLauncher`; device registry with polling per
3.9 (state changes become `SimDeviceChanged` events only when something changed); boot (the three steps), shutdown,
create (default name rule), idle shutdown of `Malachite`-owned devices, external devices left alone; companion
start/restart (backoff 1, 2, 4 s, three tries, then `Failed`); `CompanionState::ViewOnly` when the binary is missing;
toolchain probe cached for 60 s (`SimToolchainChanged` on change); everything stops on daemon shutdown (no process, no
task left: test with the fake). Never touches a device it did not create in tests.

**N2**: media socket per 3.4: single-use ticket (random 128 bits, 30 s, bound to the connecting peer's uid), socket mode
0600 in a 0700 directory, replaces a stale socket, refuses a second connection with the same ticket; fan-out by `Bytes`
clone; per-watcher queues and drop policy (C2's `WatcherQueue`); GOP cache on connect; refcount per device;
stream start on first watcher, stop **1.5 s** after the last (timer cancelled by a new watcher); `pause`/`resume`;
resize restarts only past 25 percent; poll source for `ViewOnly` (3.4); `Format` frames on every change; a watcher
that sends garbage or a line over 4 KiB is dropped; nothing is written to a closed socket twice. Tests with the fake:
two watchers get the same units, a slow watcher does not slow a fast one, the stream stops 1.5 s after the last leaves
and does not stop if a watcher returns within it, the GOP cache starts a late watcher at a keyframe.

**N3**: control per 3.7 and input per 3.5: the lease state machine (unit tests with a fake clock: person wins; agent
waits then fails; two agents serialized, no interleaving of two multi-step gestures; takeover aborts a swipe between
steps with the exact message; idle timers; `agent_interest` window); the `hid` stream open/close policy; moves coalesced
to one per 8 ms; a lost Up lifts the finger after 20 s; normalized to point mapping with orientation (table tests for
portrait, landscape left and right, upside down on a phone and a tablet, clamping, NaN and infinity rejected); text
chunking at 64 characters; key chords in the right order; person taps resolved to elements with a 150 ms budget when
`agent_interest` is set, never otherwise; activity events carry kinds and lengths, never typed text (test).

**N4**: `SimCall` -> companion/simctl for all 15 calls with the output texts of 4.2 (golden tests on text), device
resolution (name, prefix, UDID prefix, default, ambiguity message), `describe_after`, the snapshot/version rule for
`element` targets (a stale element number answers "The screen changed since sim_describe; call it again"), screenshot
files (location, count cap, release), install path guard (canonicalized, inside the agent's workdir or target dir;
symlink escapes refused; a test with `..` and a symlink), settings (3.11) read live, `sim.agent_control = ask` raising
a `PermissionRequest`, rate limit; the handlers for every request of 4.1; the `AgentEnv::sim_tools()` answer. Test
`sim_fake`: boot a fake device, watch, tap by label, describe, shutdown, with an agent and a person interleaved.

**A1**: `defs()` with the schemas of 4.2 (JSON Schema, one `required` list, `additionalProperties: false` where it
helps small models, enums as enums), `run()` that validates and builds a `SimCall` with friendly errors (what was
wrong and an example), caps (text 500 characters, `max` 200, `count` 3), `describe_after` forced for Moderate; the
tools appear in `tool_defs(true)` (so over MCP) only when `sim_tools()` is true, and are filtered by `tools_for` per
preset (Moderate gets the nine); tests with a fake `AgentEnv` for each tool's argument checks, the `ListTools` result
over the existing fake MCP handler, and the preset subsets. `prompts/sim.md` is at most 30 lines and says nothing
about tools that are not offered.

**CL1**: `mlc-client` helpers (`sim_devices`, `sim_boot`, `sim_watch`, `sim_input`, `sim_call`) and a
`MediaReader` for the media socket (header codec from `mlc_protocol::sim::media`, bounded reads, a `Stream` of
units); `mlc sim list|boot|shutdown|status|shot|describe|tap|swipe|type|button|open-url|launch|install|logs|set|watch`
(`--json`, `--device`; `watch --frames N --out DIR` saves N frames, which is how the stack is proven without a GUI);
refuses without sub-zero like the rest; help text and request names pass the porcelain test; `mlc sim` against an
in-process daemon with the fake devices (`tests/sim_cli.rs`).

**U1**: entities `SimState` (toolchain, device types, devices, per-device control, activity ring of 50, last elements,
connection to the media stream status), actions (`boot`, `shutdown`, `watch`, `input`, `call`, `frame_art`), event
reducers, gating like `can_rename` (an old daemon turns the feature off), revisions so views re-render only for what
they show, and the mock: two devices (iPhone 18 Pro, iPad Pro 13-inch (M5)), scripted activity, elements, and a
`MockMedia` that produces test-pattern frames at 30 per second only while watched.

**U2**: `geometry.rs`: pure functions (no GPUI types in the signatures that tests use): screen rectangle inside the
art area for a size and orientation, `fit`/`actual` scale, hit test (screen, bezel button, nothing), pointer to `(u, v)`
and back, ripple positions; table tests for all orientations and for the Duo's two displays; `art.rs`: loads the PNGs
named by `FrameArt` off the main thread, releases them on drop, handles `Procedural`; `frame.rs`: paints the layers of
6.2 or the procedural frame of 6.5, button states, rotation. Acceptance includes an offscreen render
(`HeadlessAppContext`, no screen capture) of: iPhone 18 Pro, iPhone Air, iPad Pro 13-inch (M5), iPhone Duo (both
displays) and iPhone SE (home button), in portrait and landscape, from both an Xcode-art `FrameArt` built from
synthetic images and the procedural frame, written to the scratch directory and looked at by the author.

**U3**: connects with the ticket, reads the framing off the main thread, applies `Format`, hands the newest frame to
the widget with at most 2 alive (stale ones dropped), `cx.notify()` only on a new frame, `Status` handling, resize
with the 25 percent rule and debounce (250 ms), `pause` on `observe_window_visibility(Hidden)`, closes the socket on
drop, reconnect with 1, 2, 4 s backoff then an error state; JPEG decode through GPUI's `ImageDecoder` into
`RenderImage`, previous image released (`cx.drop_image`); measures decode and present time and exposes the p50/p95 of
the last 300 frames for the debug footer (a hidden toggle). Tests against F1's fake (and the daemon's media socket in
N2's test harness is not required).

**U4**: `VTDecompressionSession` from SPS/PPS, Annex-B to length-prefixed, 420YpCbCr8BiPlanarFullRange output, a
`CVPixelBuffer` per frame to `gpui::surface`, session rebuild on a new SPS, flush on the discontinuity flag, three
failures in a row switch the session to JPEG (the stream is asked again with the jpeg format through a resize message
that carries the format); no leaks (frames are released; a test decodes 3000 frames and checks the live buffer count
through a counter). The test builds its own video: it **encodes** a synthetic gradient with a VideoToolbox H.264
encoder in the test, so no Apple capture is committed. Live: decodes the real stream of a booted device for 30 s with
zero decode errors.

**U5**: pointer mapping per 3.5 (down, coalesced moves, up; capture of the mouse during a drag so leaving the widget
still ends it; right-click and ctrl-click are not touches), scroll accumulation and burst end, pinch (Option-drag and
the trackpad event), keyboard capture rules of 5.4 (what is forwarded and what is not, text via the platform input,
no forwarding while an IME composes, Control+Escape releases), usage-code table, Command+V paste path; table tests for
keys and for gesture sequences; all of it without GPUI windows where possible (state machines over plain events).

**U6**: toolbar (5.1, folding order, key labels from the live bindings), picker (5.2, type-ahead, sections, row
actions, confirmations), every state panel of 5.3 with its text and its single action, `Copy install command` behavior;
offscreen renders of each state at 300 x 460 and 640 x 720; a11y roles and labels; no text clipped at the minimum size
or at the largest text zoom (the app's zoom -1..4).

**U7**: `SimulatorWidget` implementing `Widget` (`kind`, `title`, `icon`, `save_state`, `focus_handle`, `toolbar`),
registered with `KindTraits` of 5.1; composes U2 (frame), U3/U4 (stream), U5 (input), U6 (states); the overlays of 3.6 and
5.5 (elements outline and chip, ripple, trail, target outline, banner, glow, footer, Activity popover) driven by the
`SimState` events; **drop stops everything** (test: dropping the entity closes the media socket; a hidden `Dock` tab
holds no entity and no connection); `AnyView::cached` friendliness (notify only on change); the person's takeover
chip; saved state round trip. Tests with the mock and the fake: the widget in a `Dock` at three sizes, the banner
appears and disappears with `SimControlChanged`, the ripple is positioned correctly in landscape, hiding the tab
closes the stream.

**U8**: registers kind `simulator` and its glyph, a launcher entry "Simulator" (keywords), a command palette command
"Boot simulator", the Settings section (3.11 keys with plain words: "Let agents control the simulator: always / ask /
never", "Shut down simulators I started after N minutes of no use", "Video quality: automatic / H.264 / JPEG",
"Xcode MCP: detect / off"), and the `WidgetTargets` entry ("Follow the active device" plus one per device).
Platform gate: hidden from the launcher off macOS. Tests: registry has the kind; settings read and write the keys;
launcher lists it.

**Z1**: see 7.4. **Z2**: ARCHITECTURE.md sections for `mlc-sim`, the sim service, `mlc-ui-sim`, the media socket and the
tools; DECISIONS entries (the numbered decisions of 3.1 and the owner's answers to section 8); README feature line;
CLAUDE.md layering lines (`mlc-sim` depends only on `mlc-protocol`; `mlc-ui-sim`; "never boot or erase a device you did not
create in a test").

### 7.4 What needs a real simulator, and how the integrator proves it on this machine

Proved without a simulator (every package above has these in its criteria): all pure logic, framing, geometry,
mapping, the control state machine, the daemon service and the tools against the fake, the widget against the mock
and the fake, the chrome importer on synthetic bundles and (importer only) on the real chrome directories.

Needs one (Z1, in this order; each step is a command whose output is kept; the devices touched are
only ones the integrator creates and deletes; everything under a temp `MLC_HOME`. `mlc` refuses to run without a real sub-zero, also with
`MLC_SUBZERO=inproc`, so start a private `subzero run` and `mlcd` in that folder first):

1. `mlc sim list --json`: the 12 existing simulators appear, all Shutdown; toolchain says Xcode 27.3, companion present.
2. `mlc sim boot "iPhone 17 Pro" --create`: creates `Malachite iPhone 17 Pro` (the device type exists, the device does
   not: 2.1), boots it, reports the three boot steps and the time. `mlc sim status`: Booted, 402x874 pt.
3. `mlc sim watch --frames 30 --out $TMP/frames`: 30 frames saved, first keyframe within 3 s, sizes equal `describe`;
   repeated with `--format jpeg`; both decode with the widget code paths (the offscreen test loads them).
4. `mlc sim describe`: a compact list of the home screen; `mlc sim tap --label Settings`; `mlc sim describe` shows the
   Settings screen; `mlc sim screenshot` produces a file (looked at by the integrator: it is the device framebuffer,
   not the desktop, so the "no screenshots of the screen" rule is respected).
5. Control: while `mlc sim swipe --scroll down --duration 3000` runs, a second shell sends `SimInput` (through a tiny
   test program in `tests/sim_live.rs`); the swipe is aborted with the takeover message.
6. Landscape: `mlc sim set --orientation landscape_left`, wait for the frame size to flip, tap the four corners and the
   center of the *screen* in normalized coordinates, and check each point against the element frames of `describe`
   (tolerance 2 pt). Repeat on `iPad Pro 13-inch (M5)` (create and delete the device in the test) and on a Duo
   (`--hinge 180` then `0`: the display and the frame art change; touch on the inner display is the unverified part
   the skill warns about: record the result either way).
7. Build and run: `xcodebuild` a tiny generated SwiftUI app (made in a temp dir by the test, checked in as text) with
   `-destination id=<udid> -derivedDataPath <tmp>`; `mlc sim install <app> --launch`; `mlc sim describe` finds the app's
   label; `mlc sim logs --app <bundle>` returns lines.
8. `mlc sim shutdown`; the created devices are deleted; `pgrep -fl idb_companion` shows none; `simctl list devices` is as
   it was (12 devices, all Shutdown).
9. The widget, offscreen with the real daemon (`HeadlessAppContext`): watch the booted device, check that frames
   arrive in the widget's present path, that dropping the widget stops the stream within 2 s, and record the numbers of
   5.6 (CPU through `ps`, latency stamps). The owner then opens the app himself; no agent takes a screenshot of his
   screen.

Live tests live in `crates/mlc-daemon/tests/sim_live.rs` (owned by Z1), are `#[ignore]` and also require
`MLC_SIM_LIVE=1`; they create `malachite-test-<pid>` devices and always delete them, even on failure.

## 8. Risks, unknowns and decisions for the owner

### 8.1 Unknowns (nothing here was run live)

1. **Companion with Xcode 27.3.** 1.7.8 starts and answers over UDS (verified for a shut-down device); taps, video and
   accessibility on a booted device are unverified. The skill reports that companions under 1.5.1 fail silently on
   Xcode 27; 1.7.8 should be fine. The companion uses Apple's private CoreSimulator and SimulatorKit frameworks, so
   any Xcode update can break it; the view-only mode (screenshots through `simctl`) is the safety net, and the
   companion version is shown in Settings.
2. **Frame format and latency** of `video_stream` in practice, the cost of the lazy cadence, whether
   `key_frame_rate` makes the first keyframe come in under 3 s, whether the stream survives the Duo's display change.
   `video_stream` has no display selection field (the proto reserves field 7 of the HID message for an old experiment
   only), so the Duo's inner display is only reachable through the active-display behaviour.
3. **Drag as repeated DOWN** (read from source, not run), and whether the `hid` stream applies events as they arrive
   (live dragging) or when the stream ends; if the latter, drags become one `swipe` event on mouse-up (the content
   would jump instead of following the finger), and the design falls back to short HID streams of 4 to 6 events per
   16 ms.
4. **Landscape coordinate mapping**: whether HID points follow the interface orientation or the device's native one.
   The mapping is isolated in one function with table tests; the four-corner test (7.4, step 6) decides.
5. **Accessibility reads**: idb#964 (only the app node on some iOS 26+ screens), alerts and system UI; `AXBRIDGE`
   side effect (automation mode left on). The element format is taken from the skill's code, not from a captured sample.
6. **Tablet bezel geometry** (`outer = screen + sizing` when there is no composite) is unchecked until the integrator
   renders it.
7. **Boot time** and **cold-start cost** of a companion; the "booting" panel makes no promise.
8. **Quitting DeviceHub** reportedly shuts down the simulator it hosts (skill's note). If the person boots a device in
   DeviceHub and in Malachite at once, both show it; a device we booted headless should be independent. Unchecked.
9. **tonic and prost compile time and binary size**: not measured; the feature set is
   the smallest that gives a client (`channel`), and `mlc-sim` is only compiled into `mlcd`, not the UI.
10. **Sandbox**: whether `xcrun simctl` works inside an agent's Seatbelt profile was not tested; the design does not
    depend on it (agents use the tools).
11. **The Python skill** cannot run its interactive scripts here (no `idb` CLI); nothing in this design needs it.

### 8.2 Risks that are not unknowns

* Apple artwork stays out of the repository (R13). Only run-time conversion into the person's own cache. Numeric
  geometry in `devices.json` is facts, not art (decision 2).
* A booted simulator uses real memory (about 1 to 2 GB, not measured); hence the idle shutdown default.
* Input from an agent can do real things inside the simulator only (it is a sandboxed device); `sim_open_url` can open
  any URL there, `sim_install` is path-guarded, no tool touches the Mac. Typed text is not logged or evented.
* Agent loops hammering the device: rate limit plus the preset's loop detection.

### 8.3 Decisions for the owner (each has a default; the build proceeds with the default)

1. **Install the companion for people who lack it?** Default: no, show the `brew install facebook/fb/idb-companion` line;
   Malachite does not run Homebrew. (It is already installed on this machine.)
2. *(2026-12-23: both are built now; the drawn frame is also the fallback.)* **Draw all frames from `devices.json`, or import Apple's artwork at run time?** The numbers are in the repository. Drawn
   frames work for every device and need no Xcode files; imported ones look more like the real thing. Default: drawn first,
   importer later or never.
3. **Agent control default**: `on` (agents may drive; the banner and Take over are always there), with `ask` available.
4. **Idle shutdown**: devices Malachite booted are shut down after 30 minutes of no use. Default 30; 0 never.
5. **JPEG first, H.264 second** (the order of the build); both ship; `auto` prefers H.264.
6. **Images in tool results** (an `images` field on `ToolOutput` and per-provider support) is **not** in v1; screenshots
   are files. Say yes if you want models to see pictures inline later.
7. **Xcode MCP**: detection only in v1; no connection (it makes Xcode alert you, and its tool names were not
   verified). Later: let the person connect it per project.
8. **`sim_set`** (rotation, dark mode, text size, hinge, location) as one tool for agents.
9. **Erase and delete** devices: person-only, with a confirmation; never an agent tool.
10. **Record video** in the widget (person only) in v1, saved to `~/Movies/Malachite/`; agents cannot record.
11. **Install and use the ios-simulator-skill itself?** Not needed: this design covers its useful scripts natively and
    does not need Python. If you also want agents to be able to use the skill (it works for `simctl`-only parts today),
    install `idb-cli` too; those scripts would then drive the device without the banner and without taking turns.

## 9. Rules for the agents that build it

1. Edit only the files your package owns. Everything else is read-only: put the exact diff and the reason into
   the report and design around it. One agent alone edits `crates/mlc-protocol`, every `Cargo.toml` and
   `Cargo.lock`.
2. `cargo check|test|clippy -p <crate>` only; never `--workspace`, never `cargo clean`.
3. Tests use a temp `MLC_HOME`; never touch the real data directory, real sockets or running processes; never read the
   user's shell files; never print a key.
4. **Simulators**: unit and fake tests never start a real simulator or companion. Live tests are `#[ignore]` and need
   `MLC_SIM_LIVE=1`; they create their own device (`malachite-test-<pid>`), and delete it afterwards. **Never boot, shut
   down, erase, delete, rename or alter a device you did not create**, never run `idb_companion --erase|--delete|--clean`
   or `simctl erase|delete|shutdown all` on the machine's devices, never kill a process you did not start (stop yours
   by pid).
5. **Never take a screenshot of the screen.** The device framebuffer (`simctl io screenshot`) and offscreen GPUI
   renders (`HeadlessAppContext`) are fine.
6. **No Apple artwork in the repository**: no chrome PDFs, no rendered chrome PNGs, no captured home screens. Tests use
   synthetic images and synthetic PDFs.
7. Untrusted input (companion replies, accessibility JSON, plists, PDFs, `simctl` output, media frames) never panics and
   is size-bounded: say the bound in a constant and test it.
8. Every spawned process is tagged (`tag_env_here`), in its own process group, reported (`report_spawn`) and has an end.
   No shell: argument vectors only; validate UDIDs, bundle ids and paths before use.
9. Write the tests that protect real risk (wire shapes, security rules, parsing edge cases, geometry, a regression
   you fixed): no tests that restate the code.
10. Replace every stub of your package; leave no `todo!()`; remove `#[allow(dead_code)]` you no longer need.
11. Keep `cargo clippy -p <your crates> --all-targets` free of warnings.
12. GPUI: do not guess APIs; read `gpui/crates/gpui/examples/` and `gpui/docs/`. Widgets communicate only through
    `mlc-ui-state`'s `AppStore`. No GPUI call blocks the foreground thread; decoding and socket reads are off-thread.
13. The report says what is real and what is not, what you ran, and what still needs the live proof of 7.4.
