# Simulator device catalog (`devices.json`)

One entry per iPhone and iPad simulator device type of the Xcode this file was generated from (90 entries on Xcode
27.3: 46 `iphone` including the iPod touch, 44 `ipad`). It holds what the Simulator widget needs to draw every
device with its real shape: the screen, its rounded corners, the notch or Dynamic Island, the bezel, the outer body and
the hardware buttons. It is generated, committed, and read at build time (`include_str!`); the widget never reads Xcode
at run time and never ships Apple's artwork.

```sh
python3 script/gen-devices.py                  # rewrite crates/mlc-sim/data/devices.json (about 25 s)
python3 script/gen-devices.py --check          # exit 1 when the committed file differs from this machine's Xcode
python3 script/gen-devices.py --only "iPad mini"           # print matching entries, write nothing
python3 script/gen-devices.py --preview /tmp/sheets        # also draw contact sheets of the catalog numbers (PNG)
```

The script is read-only (stdlib Python; `sips` renders PDFs into a private temp dir that is removed on exit), and
deterministic: the same Xcode gives the same bytes. `--preview` draws from the catalog numbers (not from Xcode's
artwork), so it is the way to check the numbers by eye.

## Where the numbers come from

All paths in `sources` are relative to `/Library/Developer`.

| Source | Gives |
| --- | --- |
| `xcrun simctl list -j devicetypes` | the list: `id`, `name`, `model_identifier` |
| `CoreSimulator/Profiles/DeviceTypes/<name>.simdevicetype/Contents/Resources/profile.plist` | chrome id, minimum runtime, `framebufferMask` (a PDF named by UUID), `sensorBarImage`, Face ID flag |
| `.../capabilities.plist` | `displays`: pixel size, scale, ppi, declared corner radii, per display chrome id and mask |
| `.../<UUID>.pdf` (framebuffer mask) | the vector shape of the screen: corners, and a notch when there is one |
| `.../sensor_bar_class_NN.pdf` | the notch picture (fallback); **empty on every Dynamic Island device** |
| `DeviceKit/Chrome/<id>.devicechrome/Contents/Resources/chrome.json` + PDFs | bezel sizes, outer corner radius, buttons, frame colour and rim |
| `DeviceKit/chrome_map.plist`, `DeviceKit/FramebufferMasks/` | model to chrome map; fallback masks (no device needed it on this Xcode) |

## Schema (`schema_version` 1)

Units are points (pt) unless a key says `px` or `mm`; the origin is the top left of the thing described, y grows down.
A device is drawn in portrait. Add fields only; never reuse or retype one.

Top level: `schema_version`, `generator`, `xcode: {version, build}`, `units`, `source_root`, `devices: []`.

Per device (the primary display is described by the top-level keys; see `inner_displays` for the Duo):

| Key | Meaning |
| --- | --- |
| `id` | CoreSimulator device type identifier, e.g. `com.apple.CoreSimulator.SimDeviceType.iPhone-17-Pro` (what `simctl create` takes) |
| `name`, `family` | marketing name (RAM variants end `(16GB)`); `iphone` or `ipad` (the iPod touch is `iphone`) |
| `model_identifier`, `min_runtime` | `iPhone18,1`; lowest iOS the type can run |
| `orientation` | always `portrait` |
| `screen` | `width_pt, height_pt, scale, width_px, height_px, ppi, width_mm, height_mm` (physical screen size from the ppi) |
| `corner_radius_pt` | the largest screen corner radius, measured (below); 0 when the screen is square |
| `corner_radii_pt` | `[ul, ur, lr, ll]`, measured; differs per corner only on the Duo's cover display |
| `corner_radius_declared_pt` | what `capabilities.plist` says, same order (kept for comparison; may be null) |
| `cutout` | `{kind, x_pt, y_pt, width_pt, height_pt, radius_pt, shoulder_pt}` inside the screen, kind `none`, `notch`, `island` (`pill` is reserved); zeros when `none`. `shoulder_pt` is how far a notch's top corners flare outwards beyond its body (0 for an island) |
| `cutout_note` | present when the cutout is an estimate, says why |
| `cutout_in_mask` | the notch is part of the framebuffer mask (the screen's own pixels are transparent there) |
| `chrome_id` | Xcode's chrome identifier (`com.apple.dt.devicekit.chrome.phone11`) |
| `bezel` | `{top, right, bottom, left}`: from the screen edge to the outer edge of the body |
| `device` | `{width_pt, height_pt}` = screen plus bezel: the body without protruding buttons |
| `device_corner_radius_pt` | outer corner radius of the body |
| `frame_rim_pt` | thickness of the metal rim at the outer edge before the black bezel starts |
| `colors` | `[{name, hex}]`, the frame finish; one entry (Xcode ships one finish per chrome); `colors_confidence` |
| `home_button`, `has_chrome_artwork` | a home button on the front; Xcode has real artwork for this chrome (false for the Duo: placeholder) |
| `chrome_placeholder` | true when Xcode's chrome picture is its flat orange "unreleased" placeholder |
| `buttons` | list, below |
| `native_rotation_deg` | `nativeRotation` of the display (iPads report 270: the panel is landscape native, the catalog is portrait) |
| `foldable`, `inner_displays` | Duo only: the other integrated display(s), same fields as the top level plus `role` and `device_name` |
| `sources` | the files the numbers came from |
| `confidence` | `{screen, corners, cutout, bezel, device_corner, buttons}`, each `measured`, `derived` or `estimated` |

`confidence`: **measured** is read from a file or measured from a rendered shape; **derived** follows from other measured
facts (a screen without a mask is square; a placeholder chrome keeps Xcode's geometry but not its picture); **estimated**
is a labelled guess. Individual estimated buttons carry their own `"confidence": "estimated"`.

### Buttons

`{side, kind, offset_pt, length_pt, thickness_pt, protrude_pt, protrude_hover_pt}` in **device frame coordinates**
(origin at the top left of `device`, buttons not included).

* `side`: `left`, `right`, `top`, or `front` (the home button).
* `kind`: `action` (Action button), `mute` (ringer switch), `volume_up`, `volume_down`, `power`, `camera_control`, `home`.
* `offset_pt`: where the button starts along its edge: from the top for `left`/`right`, from the left for `top`.
  For `front`/`home` it is the **centre** x, and `center_from_bottom_pt` is the centre's distance from the bottom edge;
  `length_pt` and `thickness_pt` are both the diameter.
* `length_pt` runs along the edge, `thickness_pt` across it.
* `protrude_pt`: how far the button sticks out of the body at rest (Xcode draws them under the body, mostly hidden: 1 to
  2 pt; negative means recessed). `protrude_hover_pt` is the same with the pointer over it (5 to 7 pt): use it for the
  hover and click feedback.
* Source: Xcode's `chrome.json` (`inputs`: anchor, align, offsets, image sizes; offsets are in the chrome window, which has
  `devicePadding` around the body, subtracted here). A `trailing` x offset counts from the right edge of the window.
* Camera Control is not in Xcode's chrome. It is **estimated** for the iPhone 16, 17 and 18 Pro families (right side,
  from 0.575 of the body height, 9% long) and says so.

## How each measurement was made

* **Corner radius.** The mask PDF is rendered by `sips` at up to 2 px per point and its alpha channel is read. Apple's
  corners are continuous curves, not circles, so the radius is defined by the inset of the shape along the 45 degree
  diagonal: `inset = r * (1 - 1/sqrt(2))`, with the alpha = 128 crossing interpolated between pixels. Every corner is
  measured. Result vs `capabilities.plist`: iPhone 17 Pro 62.3 vs 62, iPhone 13 47.6 vs 47.3, iPad Pro 13 31.6 vs 30,
  iPad Air 18.5 vs 18 (a few differ more: iPhone 13 mini 42.8 vs 44, iPad A16 22.3 vs 25, iPhone Air 65.3 vs 62).
  The measured value is the one to draw with a plain circular corner: a rounded rectangle built from the catalog
  (screen, corner radii, notch) disagrees with the Apple mask by at most 1.5 pt at any pixel, 0.1 % of pixels or fewer.
* **Notch.** On notch phones the notch is part of the mask: the transparent bite at the top centre. `width_pt` and
  `height_pt` are measured a third of the way down (body) and at the first opaque row under the centre, `shoulder_pt` is
  the flare at the very top, `radius_pt` is the bottom corner radius by the same diagonal method on the inverted alpha.
  The sensor bar picture (`width` 176 for iPhone 14) is the notch including its shoulders and agrees (162 + 2 x 7).
* **Dynamic Island.** Xcode's sensor bar PDF is an empty page on every island device: the OS draws the island itself, so
  nothing can be measured. The numbers are public ones, **estimated**: 126 x 37 pt, fully rounded, centred, top at 11 pt
  (iPhone 14 Pro to 16 Plus) or 14 pt (iPhone 16 Pro, the 17 family, Air, the 18 Pro family).
* **Bezel and body.** `chrome.json` `images.sizing` (left, right, top, bottom width of the nine-slice frame) and
  `paths.simpleOutsideBorder.cornerRadiusX`. Check: the outer radius is about the screen radius plus the bezel (62 + 18 = 80
  on the iPhone 17 Pro). Two chromes ship a pre-composed picture 1 pt narrower per side (phone11, phone12); the sizing is
  used. The bezels are Xcode's, which are wider on iPads (46 to 60 pt) than the real hardware.
* **Frame colour and rim.** The left edge strip of the chrome is rendered at 4x; the colour is its most common opaque
  non-black colour and the rim is the span before it turns black.

## What to know when drawing

* Xcode has chrome for every device here, but for **iPhone Duo** it is a flat orange placeholder with the word
  "unreleased" (`chrome_placeholder`, `has_chrome_artwork: false`); its geometry is kept, `colors` is a neutral default.
  The widget draws all devices procedurally from these numbers (rounded rectangle for the body, `colors[0]` for the frame,
  black bezel, the screen with `corner_radii_pt`, the cutout, buttons), so a missing or placeholder chrome only changes
  the confidence flags. The same recipe covers a future device type that is not in the file (`gen-devices.py` itself
  falls back to family estimates when no chrome is found, flagged `estimated`).
* **iPhone Duo** is a two display foldable: the cover display (`screen` 466 x 678 pt, left corners 7.5 pt, right corners
  58.7 pt: the left side is the spine) and an inner display of 669 x 951 pt (`inner_displays[0]`, `native_rotation_deg`
  270, chrome `phone14` is also a placeholder, its button list is unusable: the art is rotated). The cover display is
  what `simctl` shows by default; draw that one and treat the inner display as a later step. The Duo has Touch ID and no
  Face ID; its cutout is `none`, estimated.
* iPad and old iPhone entries with a home button have a square screen; `corner_radius_declared_pt` is wrong there on one
  entry (iPad Air 3rd generation says 18, no mask exists).
* Several entries share one shape (RAM variants, the iPhone 17 and 18 Pro, 13 and 14). Key on `id`, not on a shape.
* Numbers are Xcode points. Window size = `device.width_pt` x `device.height_pt` plus the largest `protrude_hover_pt`
  on each side.
