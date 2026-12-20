//! Background removal with Apple Vision (`remove_background`, capability `media.cutout`; docs/specs: the daemon runs
//! it, never the agents' sandbox, which refuses `osascript`).
//!
//! One fixed JavaScript-for-Automation script ([`SCRIPT`]) runs with `osascript -l JavaScript -e` in the narrow
//! profile of `Runner::run_narrow`, as [`super::pdf`] does: what it works on comes only as arguments, never as script
//! text. The image's bytes are first copied into the call's own scratch folder (`in.<ext>`), so the script never
//! opens a working copy and the file cannot change between the checks and the cut. The script writes `out.png` (or
//! `out-<n>.png` per subject for `each`) and its answer `answer.json` there; all its writes are non-atomic, because
//! an atomic write stages outside the folder and the profile refuses it.
//!
//! Vision (`VNGenerateForegroundInstanceMaskRequest`, macOS 14+) misses parts of a figure when a few pixels change,
//! so it runs three times: on the image and on it grown by 6% and 12% with stretched edges, and the passes are joined.
//! Subjects are numbered in reading order (rows, then columns). Only one cutout runs at a time per daemon (measured:
//! about 560 MB of memory at 64 MP and 900 MB at 90 MP, 1.5 to 2 s more per subject for `each` at that size), with its
//! own [`CUTOUT_TIMEOUT`], and images over [`CUTOUT_MAX_PIXELS`] are refused. Cut PNGs are read back up to
//! [`MAX_PNG_BYTES`] in all; a bigger result is refused with a sentence that says how to make it smaller.

use super::{PerceiveError, Runner, OSASCRIPT};
use mlc_protocol::attachment as att;
use mlc_protocol::media::{Region, Subject, SubjectPick, CUTOUT_MAX_PIXELS, CUTOUT_MIN_REGION};
use serde::Deserialize;
use std::path::Path;
use tokio::sync::Semaphore;

/// The extra Vision passes, as margins in percent of the image.
const PASSES: &str = "6,12";
/// Largest answer file read back.
const MAX_ANSWER_BYTES: u64 = 1024 * 1024;
/// Largest cut PNG read back, and the most all the pieces of one cut may hold together (a full-size RGBA PNG of a
/// detailed 100 MP photo is well over the 64 MB the other image tools write).
pub const MAX_PNG_BYTES: u64 = mlc_protocol::media::HARD_MAX_BYTES;
/// How long one cut may run when the runner has the usual perceive limit (a runner given its own limit keeps it): three Vision passes and a full-size mask
/// and PNG per subject take far longer than the other perceive tools at 100 MP. Cuts run one at a time, so a long one
/// holds up no other work than the next cut.
pub const CUTOUT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(180);
/// Largest input image, in bytes.
pub const MAX_CUTOUT_BYTES: u64 = mlc_protocol::media::HARD_MAX_BYTES;

/// One cutout at a time per daemon: each holds a few hundred MB while it runs.
static ONE_AT_A_TIME: Semaphore = Semaphore::const_new(1);

/// The script. `run(argv)`: `[0]` the input image, `[1]` the output PNG, `[2]` the answer file, `[3]` the subjects
/// (`all`, `largest`, `each`, `1,3`), `[4]` `crop` or `keep`, `[5]` a region `x,y,w,h` or empty, `[6]` the extra passes
/// (`6,12`), `[7]` the most pixels. See its own comments for the answer.
pub const SCRIPT: &str = r#"ObjC.import('Foundation');
ObjC.import('Vision');
ObjC.import('CoreImage');
ObjC.import('CoreVideo');
ObjC.import('CoreGraphics');
// Background removal with Apple Vision (VNGenerateForegroundInstanceMaskRequest, macOS 14+), for Malachite.
// run(argv): [0] the input image, [1] the output PNG, [2] the answer file (JSON), [3] which subjects: `all`,
// `largest`, `each` (every subject to its own file `<output minus .png>-<n>.png`) or numbers like `1,3`;
// [4] `crop` (each output cut down to what it keeps) or `keep` (the input's size); [5] a region `x,y,w,h` of the
// image to work on, or empty for all of it; [6] extra passes as margins in percent (`6,12`; empty: one pass);
// [7] the most pixels accepted (width x height as shown), or empty for no limit.
// What it works on comes only as arguments: no file name or model text is ever part of the script.
// Coordinates are pixels of the image as shown (EXIF orientation applied; inside the region when one is given),
// origin top left. Subjects are numbered in reading order: rows top to bottom, then left to right in a row. Answers
//   {width, height, subjects: [{n, x, y, w, h, share}], kept: [n...], files: [{n, x, y, w, h, kept}]}
// (share: the subject's part of all subjects' area; files: each output's place in the input and the part of the
// input it keeps; n = 0 for one combined output; width and height are the whole image's, also with a region) or
// {error: unavailable | unreadable | too_large | region | no_subject | subject | write} or {error: vision, message}
// (Vision itself failed on the image: its own words).
// Vision's model works on a small copy of the image and can miss part of a figure (a head, a hole in dark clothes)
// when a few pixels change. Each extra pass runs it on the image grown by that margin (edges stretched outwards); an
// instance found there joins the subject that holds most of its box, or becomes a subject of its own.
var RAW = (function () { var d = $.NSMutableDictionary.alloc.init; d.setObjectForKey($.NSNull.null, $.kCIImageColorSpace); return d; })();
var CTX = (function () { var d = $.NSMutableDictionary.alloc.init; d.setObjectForKey($.NSNull.null, $.kCIContextWorkingColorSpace); return $.CIContext.contextWithOptions(d); })();
function done(out, value) {
  var s = $(JSON.stringify(value));
  if (!s.writeToFileAtomicallyEncodingError(out, false, $.NSUTF8StringEncoding, $())) throw new Error('cannot write the result');
  return 'ok';
}
function rect(x, y, w, h) { return $.CGRectMake(x, y, w, h); }
function move(img, dx, dy) { return img.imageByApplyingTransform($.CGAffineTransformMakeTranslation(dx, dy)); }
function filter(name, values) {
  var f = $.CIFilter.filterWithName(name);
  for (var k in values) f.setValueForKey(values[k], k);
  return f.outputImage;
}
function most(a, b) { return a ? (b ? filter('CIMaximumCompositing', {inputImage: a, inputBackgroundImage: b}) : a) : b; }
// One byte per pixel of `img` (raw, no colour matching) as a string of Latin-1 characters, top row first.
function bytesOf(img, w, h) {
  var data = $.NSMutableData.dataWithLength(w * h);
  CTX.renderToBitmapRowBytesBoundsFormatColorSpace(img, data.mutableBytes, w, rect(0, 0, w, h), $.kCIFormatR8, $());
  return ObjC.unwrap($.NSString.alloc.initWithDataEncoding(data, $.NSISOLatin1StringEncoding)) || '';
}
function area(b) { return Math.max(0, b.x1 - b.x0) * Math.max(0, b.y1 - b.y0); }
function meet(a, b) { return {x0: Math.max(a.x0, b.x0), y0: Math.max(a.y0, b.y0), x1: Math.min(a.x1, b.x1), y1: Math.min(a.y1, b.y1)}; }
function join(a, b) { return {x0: Math.min(a.x0, b.x0), y0: Math.min(a.y0, b.y0), x1: Math.max(a.x1, b.x1), y1: Math.max(a.y1, b.y1)}; }
// The text of an NSError left in a Ref, at most 200 characters.
function why(ref) {
  try { var e = ref[0]; if (e && !e.isNil()) return String(ObjC.unwrap(e.localizedDescription)).slice(0, 200); } catch (x) {}
  return 'no reason given';
}
function run(argv) {
  var input = argv[0], output = argv[1], out = argv[2], which = argv[3] || 'all', crop = argv[4] === 'crop';
  if (typeof $.VNGenerateForegroundInstanceMaskRequest !== 'function') return done(out, {error: 'unavailable'});
  var opts = $.NSMutableDictionary.alloc.init;
  opts.setObjectForKey(true, $.kCIImageApplyOrientationProperty);
  var src = $.CIImage.imageWithContentsOfURLOptions($.NSURL.fileURLWithPath(input), opts);
  if (src.isNil()) return done(out, {error: 'unreadable'});
  // The output keeps the input's RGB colour space (Display P3 stays P3); grey or CMYK input becomes sRGB.
  var cs = src.colorSpace;
  if (!cs || Number($.CGColorSpaceGetModel(cs)) !== Number($.kCGColorSpaceModelRGB)) cs = $.CGColorSpaceCreateWithName($.kCGColorSpaceSRGB);
  var W = Number(src.extent.size.width), H = Number(src.extent.size.height);
  if (!(W > 0 && H > 0)) return done(out, {error: 'unreadable'});
  if (argv[7] && W * H > Number(argv[7])) return done(out, {error: 'too_large', width: W, height: H});
  var IW = W, IH = H;
  src = move(src, -Number(src.extent.origin.x), -Number(src.extent.origin.y));
  if (argv[5]) {
    var g = argv[5].split(',').map(function (v) { return /^\d+$/.test(v) ? parseInt(v, 10) : -1; });
    if (g.length !== 4 || g.some(function (v) { return v < 0; }) || g[2] < 16 || g[3] < 16 || g[0] + g[2] > W || g[1] + g[3] > H)
      return done(out, {error: 'region', width: W, height: H});
    src = move(src.imageByCroppingToRect(rect(g[0], H - g[1] - g[3], g[2], g[3])), -g[0], -(H - g[1] - g[3]));
    W = g[2]; H = g[3];
  }
  // The passes: Vision on the image, then on it grown by each margin. Each instance: its pass, id, box and area in
  // the input's pixels (from the instance mask: one byte per pixel, 0 background, k instance k).
  var passes = [], failed = null, margins = [0].concat((argv[6] ? argv[6].split(',') : []).map(function (p) { return parseInt(p, 10); }).filter(function (p) { return p > 0 && p <= 50; }));
  margins.forEach(function (pct) {
    if (failed !== null) return;
    var dx = Math.round(W * pct / 100), dy = Math.round(H * pct / 100), PW = W + 2 * dx, PH = H + 2 * dy;
    var img = pct ? move(src.imageByClampingToExtent, dx, dy).imageByCroppingToRect(rect(0, 0, PW, PH)) : src;
    var handler = $.VNImageRequestHandler.alloc.initWithCIImageOptions(img, $());
    var req = $.VNGenerateForegroundInstanceMaskRequest.alloc.init;
    var err = Ref();
    // Vision failing on the image itself (its model, the GPU, the pixel format) is not the same as finding nothing.
    if (!handler.performRequestsError($([req]), err)) { if (!pct) failed = why(err); return; }
    if (req.results.isNil() || Number(req.results.count) === 0) return;
    var obs = req.results.objectAtIndex(0), n = Number(obs.allInstances.count);
    if (n === 0) return;
    var im = $.CIImage.imageWithCVPixelBufferOptions(obs.instanceMask, RAW);
    var mw = Number(im.extent.size.width), mh = Number(im.extent.size.height), s = bytesOf(im, mw, mh);
    var bx = [];
    for (var k = 0; k <= n; k++) bx.push({a: 0, x0: mw, y0: mh, x1: -1, y1: -1});
    for (var i = 0; i < s.length; i++) {
      var v = s.charCodeAt(i);
      if (v > 0 && v <= n) {
        var b = bx[v], x = i % mw, y = (i - x) / mw;
        b.a++;
        if (x < b.x0) b.x0 = x;
        if (x > b.x1) b.x1 = x;
        if (y < b.y0) b.y0 = y;
        if (y > b.y1) b.y1 = y;
      }
    }
    var pass = {obs: obs, handler: handler, dx: dx, dy: dy, inst: []}, sx = PW / mw, sy = PH / mh;
    for (var j = 1; j <= n; j++) {
      if (bx[j].a === 0) continue;
      var whole = {x0: bx[j].x0 * sx - dx, y0: bx[j].y0 * sy - dy, x1: (bx[j].x1 + 1) * sx - dx, y1: (bx[j].y1 + 1) * sy - dy};
      var inside = meet(whole, {x0: 0, y0: 0, x1: W, y1: H});
      // An instance that lies mostly in the stretched margin is an echo of the edge, not a subject.
      if (area(inside) < 0.5 * area(whole)) continue;
      pass.inst.push({id: j, box: inside, a: bx[j].a * sx * sy});
    }
    if (pct && !passes.length) return;
    passes.push(pass);
  });
  if (failed !== null) return done(out, {error: 'vision', message: failed});
  // Subjects: the first pass's instances, then every other instance joins the subject holding most of its box, or
  // starts its own. A subject is its parts [pass, instance id].
  var subs = [];
  passes.forEach(function (pass, pi) {
    pass.inst.forEach(function (it) {
      var best = null, held = 0.5;
      if (pi > 0) subs.forEach(function (sb) { var f = area(meet(it.box, sb.box)) / Math.max(1, area(it.box)); if (f >= held) { held = f; best = sb; } });
      if (best) { best.parts.push([pi, it.id]); best.box = join(best.box, it.box); best.a = Math.max(best.a, it.a); }
      // A new subject found only with a margin must not be the whole picture (the grown image framed as one object).
      else if (pi === 0 || area(it.box) < 0.8 * W * H) subs.push({parts: [[pi, it.id]], box: it.box, a: it.a});
    });
  });
  if (!subs.length) return done(out, {error: 'no_subject'});
  // Reading order: by centre height, a subject joins the row whose first subject's height holds its centre (and whose
  // centre lies inside its own height), else starts the next row; each row runs left to right by centre.
  subs.sort(function (p, q) { return (p.box.y0 + p.box.y1) - (q.box.y0 + q.box.y1) || p.box.x0 - q.box.x0; });
  var rows = [];
  subs.forEach(function (sb) {
    var row = rows.length ? rows[rows.length - 1] : null, a = row ? row[0].box : null;
    if (row && (sb.box.y0 + sb.box.y1) / 2 <= a.y1 && (a.y0 + a.y1) / 2 >= sb.box.y0) row.push(sb); else rows.push([sb]);
  });
  subs = [];
  rows.forEach(function (row) {
    row.sort(function (p, q) { return (p.box.x0 + p.box.x1) - (q.box.x0 + q.box.x1) || p.box.y0 - q.box.y0; });
    subs = subs.concat(row);
  });
  var total = 0;
  subs.forEach(function (sb) { total += sb.a; });
  var subjects = subs.map(function (sb, j) {
    var x0 = Math.floor(sb.box.x0), y0 = Math.floor(sb.box.y0);
    return {n: j + 1, x: x0, y: y0, w: Math.min(W, Math.ceil(sb.box.x1)) - x0, h: Math.min(H, Math.ceil(sb.box.y1)) - y0, share: Math.round(1000 * sb.a / total) / 1000};
  });
  var kept = [], n = subs.length;
  if (which === 'all' || which === 'each') { for (var c = 1; c <= n; c++) kept.push(c); }
  else if (which === 'largest') {
    var top = 0;
    for (var d = 1; d < n; d++) if (subs[d].a > subs[top].a) top = d;
    kept.push(top + 1);
  } else {
    var list = which.split(',');
    for (var e = 0; e < list.length; e++) {
      if (!/^\s*\d+\s*$/.test(list[e])) return done(out, {error: 'subject', width: IW, height: IH, subjects: subjects});
      var m = parseInt(list[e], 10);
      if (!(m >= 1 && m <= n)) return done(out, {error: 'subject', width: IW, height: IH, subjects: subjects});
      if (kept.indexOf(m) < 0) kept.push(m);
    }
  }
  // The soft mask (0..1, the input's size) of some parts, `first` = only those of the first pass or only the others.
  function maskOf(group, first) {
    var r = null;
    group.forEach(function (sb) {
      var byPass = {};
      sb.parts.forEach(function (pt) { if ((pt[0] === 0) === first) (byPass[pt[0]] = byPass[pt[0]] || []).push(pt[1]); });
      for (var pi in byPass) {
        var pass = passes[pi], set = $.NSMutableIndexSet.alloc.init;
        byPass[pi].forEach(function (id) { set.addIndex(id); });
        var mk = $.CIImage.imageWithCVPixelBufferOptions(pass.obs.generateScaledMaskForImageForInstancesFromRequestHandlerError(set, pass.handler, $()), RAW);
        r = most(r, move(mk.imageByCroppingToRect(rect(pass.dx, pass.dy, W, H)), -pass.dx, -pass.dy));
      }
    });
    return r;
  }
  // Subjects `ns`: what the first pass saw of them, plus what the other passes added outside every other subject.
  function maskFor(ns) {
    var group = ns.map(function (m) { return subs[m - 1]; }), rest = subs.filter(function (sb, j) { return ns.indexOf(j + 1) < 0; });
    var own = maskOf(group, true), added = maskOf(group, false), others = rest.length ? maskOf(rest, true) : null;
    if (added && others) added = filter('CIMultiplyCompositing', {inputImage: added, inputBackgroundImage: filter('CIColorInvert', {inputImage: others})});
    var black = $.CIImage.imageWithColor($.CIColor.colorWithRedGreenBlue(0, 0, 0));
    return most(most(own, added), black).imageByCroppingToRect(rect(0, 0, W, H));
  }
  // Cut `ns` out to `path`: where the output sits and the part of the input it keeps; null when it cannot write.
  function cut(ns, path, cropped) {
    var mask = maskFor(ns);
    var f = Math.min(1, 1024 / Math.max(W, H)), lw = Math.max(1, Math.round(W * f)), lh = Math.max(1, Math.round(H * f));
    var lo = bytesOf(mask.imageByApplyingTransform($.CGAffineTransformMakeScale(lw / W, lh / H)), lw, lh);
    var sum = 0, x0 = lw, y0 = lh, x1 = -1, y1 = -1;
    for (var i = 0; i < lo.length; i++) {
      var v = lo.charCodeAt(i);
      if (v === 0) continue;
      sum += v;
      var x = i % lw, y = (i - x) / lw;
      if (x < x0) x0 = x;
      if (x > x1) x1 = x;
      if (y < y0) y0 = y;
      if (y > y1) y1 = y;
    }
    var r = {x: 0, y: 0, w: W, h: H, kept: Math.round(1000 * sum / 255 / (lw * lh)) / 1000};
    if (cropped && x1 >= 0) {
      // One low-resolution pixel of slack on each side, so no soft edge is cut.
      var X0 = Math.max(0, Math.floor((x0 - 1) * W / lw)), Y0 = Math.max(0, Math.floor((y0 - 1) * H / lh));
      var X1 = Math.min(W, Math.ceil((x1 + 2) * W / lw)), Y1 = Math.min(H, Math.ceil((y1 + 2) * H / lh));
      r = {x: X0, y: Y0, w: X1 - X0, h: Y1 - Y0, kept: r.kept};
    }
    var img = filter('CIBlendWithMask', {inputImage: src, inputBackgroundImage: $.CIImage.emptyImage, inputMaskImage: mask});
    img = move(img.imageByCroppingToRect(rect(r.x, H - r.y - r.h, r.w, r.h)), -r.x, -(H - r.y - r.h));
    var data = $.CIContext.contextWithOptions($()).PNGRepresentationOfImageFormatColorSpaceOptions(img, $.kCIFormatRGBA8, cs, $());
    if (data.isNil() || !data.writeToFileAtomically(path, false)) return null;
    return r;
  }
  var files = [], groups = which === 'each' ? kept.map(function (m) { return [m]; }) : [kept];
  for (var t = 0; t < groups.length; t++) {
    var each = which === 'each', path = each ? output.replace(/\.png$/i, '') + '-' + groups[t][0] + '.png' : output;
    var r = cut(groups[t], path, crop || each);
    if (!r) return done(out, {error: 'write'});
    r.n = each ? groups[t][0] : 0;
    files.push(r);
  }
  return done(out, {width: IW, height: IH, subjects: subjects, kept: kept, files: files});
}
"#;

/// What to cut.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CutOptions {
    pub pick: SubjectPick,
    /// Cut each output down to what it keeps (`each` always crops).
    pub crop: bool,
    /// Work only on this part of the image.
    pub region: Option<Region>,
    /// The most pixels accepted (clamped to [`CUTOUT_MAX_PIXELS`]).
    pub max_pixels: u64,
}

impl Default for CutOptions {
    fn default() -> Self { CutOptions { pick: SubjectPick::All, crop: false, region: None, max_pixels: CUTOUT_MAX_PIXELS } }
}

/// One PNG the cut made.
#[derive(Clone, Debug, PartialEq)]
pub struct CutPiece {
    /// The subject it holds; 0 for one combined output.
    pub subject: u32,
    /// Where it sits in the input image (region offset included) and its size: its top-left corner is (x, y).
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
    /// The part of the area worked on (the image, or the region) it keeps, 0 to 1.
    pub kept: f32,
    /// The RGBA PNG.
    pub png: Vec<u8>,
}

/// What a cut found and made.
#[derive(Clone, Debug, PartialEq)]
pub struct Cutout {
    /// The whole input image as shown (EXIF orientation applied).
    pub width: u32,
    pub height: u32,
    /// Every subject Vision found, in reading order, boxes in pixels of the input image (region offset included).
    pub subjects: Vec<Subject>,
    /// The subject numbers kept.
    pub kept_subjects: Vec<u32>,
    /// The PNGs: one, or one per subject for `each`.
    pub pieces: Vec<CutPiece>,
}

impl Cutout {
    /// The part of the whole input image's pixels kept, 0 to 1.
    pub fn kept(&self, region: Option<Region>) -> f32 {
        let all = (self.width as f64 * self.height as f64).max(1.0);
        let area = region.map(|r| r.w as f64 * r.h as f64).unwrap_or(all);
        let sum: f64 = self.pieces.iter().map(|p| p.kept as f64).sum();
        (sum * area / all).clamp(0.0, 1.0) as f32
    }
}

/// Why a cut did not happen. `Display` is a plain sentence for the agent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CutoutError {
    /// This Mac cannot do it (no `osascript`, or Vision lacks the request: macOS before 14).
    Unavailable(String),
    /// The input or the options cannot be used; the text says what to do.
    Input(String),
    /// Vision or the tool failed.
    Failed(String),
}

impl std::fmt::Display for CutoutError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CutoutError::Unavailable(s) | CutoutError::Input(s) | CutoutError::Failed(s) => f.write_str(s),
        }
    }
}

impl std::error::Error for CutoutError {}

fn unavailable() -> CutoutError {
    CutoutError::Unavailable("Background removal is not available on this Mac: it needs Apple Vision (macOS 14 or later) and /usr/bin/osascript.".into())
}

impl From<PerceiveError> for CutoutError {
    fn from(e: PerceiveError) -> Self {
        match e {
            PerceiveError::Missing { .. } => unavailable(),
            PerceiveError::Input(s) => CutoutError::Input(s),
            // `ObjC.import('Vision')` throws where the framework is missing.
            PerceiveError::Failed { message, .. } if message.contains("Vision") && message.contains("rror") => unavailable(),
            PerceiveError::Failed { message, .. } => CutoutError::Failed(format!("Background removal failed: {message}.")),
            PerceiveError::Io(s) => CutoutError::Failed(s),
        }
    }
}

/// Whether this Mac has the program the cut runs (Vision itself is checked by the script).
pub fn available() -> bool { super::is_executable(Path::new(OSASCRIPT)) }

#[derive(Deserialize)]
struct RawSubject {
    n: f64,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    #[serde(default)]
    share: f64,
}

#[derive(Deserialize)]
struct RawFile {
    n: f64,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    #[serde(default)]
    kept: f64,
}

#[derive(Deserialize)]
struct RawAnswer {
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    width: f64,
    #[serde(default)]
    height: f64,
    #[serde(default)]
    subjects: Vec<RawSubject>,
    #[serde(default)]
    kept: Vec<f64>,
    #[serde(default)]
    files: Vec<RawFile>,
    #[serde(default)]
    message: Option<String>,
}

/// The script's answer.
#[derive(Clone, Debug, PartialEq)]
enum Answer {
    Cut { width: u32, height: u32, subjects: Vec<Subject>, kept: Vec<u32>, files: Vec<(u32, Region, f32)> },
    Unavailable,
    Unreadable,
    TooLarge { width: u32, height: u32 },
    Region { width: u32, height: u32 },
    NoSubject,
    Subject { subjects: Vec<Subject> },
    Write,
    /// Vision failed on the image (its words).
    Vision(String),
    Other(String),
}

fn px(v: f64) -> u32 { if v.is_finite() { v.round().clamp(0.0, u32::MAX as f64) as u32 } else { 0 } }

fn share(v: f64) -> f32 { if v.is_finite() { v.clamp(0.0, 1.0) as f32 } else { 0.0 } }

impl Answer {
    fn parse(bytes: &[u8]) -> Result<Answer, CutoutError> {
        let raw: RawAnswer = serde_json::from_slice(bytes).map_err(|e| CutoutError::Failed(format!("Vision gave an answer Malachite cannot read ({e}).")))?;
        let (width, height) = (px(raw.width), px(raw.height));
        let subjects = || raw.subjects.iter().map(|s| Subject { n: px(s.n), x: px(s.x), y: px(s.y), w: px(s.w), h: px(s.h), share: share(s.share) }).collect::<Vec<_>>();
        Ok(match raw.error.as_deref() {
            None => Answer::Cut {
                width,
                height,
                subjects: subjects(),
                kept: raw.kept.iter().map(|&n| px(n)).collect(),
                files: raw.files.iter().map(|f| (px(f.n), Region { x: px(f.x), y: px(f.y), w: px(f.w), h: px(f.h) }, share(f.kept))).collect(),
            },
            Some("unavailable") => Answer::Unavailable,
            Some("unreadable") => Answer::Unreadable,
            Some("too_large") => Answer::TooLarge { width, height },
            Some("region") => Answer::Region { width, height },
            Some("no_subject") => Answer::NoSubject,
            Some("subject") => Answer::Subject { subjects: subjects() },
            Some("write") => Answer::Write,
            Some("vision") => Answer::Vision(raw.message.as_deref().unwrap_or("").chars().filter(|c| !c.is_control()).take(200).collect::<String>().trim().to_string()),
            Some(e) => Answer::Other(e.chars().take(40).collect()),
        })
    }
}

/// `n: x,y w x h` for each subject, for a message.
pub fn subject_list(subjects: &[Subject]) -> String {
    subjects.iter().map(|s| format!("{}: {},{} {}x{}", s.n, s.x, s.y, s.w, s.h)).collect::<Vec<_>>().join("; ")
}

/// Cut the subjects of `image` (the file's bytes; `shown` names it in messages) out onto transparency. Waits while
/// another cut runs. Subject boxes and piece offsets are in pixels of the whole input image.
pub async fn cut(run: &Runner, image: &[u8], shown: &str, opts: &CutOptions) -> Result<Cutout, CutoutError> {
    if image.is_empty() {
        return Err(CutoutError::Input(format!("{shown} is empty.")));
    }
    if image.len() as u64 > MAX_CUTOUT_BYTES {
        return Err(CutoutError::Input(format!("{shown} is {}; background removal takes images up to {}.", att::human_size(image.len() as u64), att::human_size(MAX_CUTOUT_BYTES))));
    }
    let head = &image[..image.len().min(mlc_policy::media::HEAD_BYTES)];
    let sniffed = match mlc_policy::media::sniff_input(head) {
        Ok(s) if s.class == mlc_protocol::media::MediaClass::Image => s,
        _ => return Err(CutoutError::Input(format!("{shown} is not an image (its content does not start like PNG, JPEG, HEIC, GIF, TIFF or WebP)."))),
    };
    if let Some(r) = opts.region
        && (r.w < CUTOUT_MIN_REGION || r.h < CUTOUT_MIN_REGION)
    {
        return Err(CutoutError::Input(format!("region must be at least {CUTOUT_MIN_REGION} x {CUTOUT_MIN_REGION} pixels.")));
    }
    if !available() {
        return Err(unavailable());
    }
    let _turn = ONE_AT_A_TIME.acquire().await.map_err(|_| CutoutError::Failed("Background removal is shutting down.".into()))?;
    let dir = run.scratch()?;
    let ext: String = sniffed.ext.chars().filter(|c| c.is_ascii_alphanumeric()).take(8).collect();
    let input = dir.write(&format!("in.{}", if ext.is_empty() { "img" } else { &ext }), image).await?;
    let output = dir.file("out.png");
    let answer = dir.file("answer.json");
    let region = opts.region.map(|r| format!("{},{},{},{}", r.x, r.y, r.w, r.h)).unwrap_or_default();
    let max = opts.max_pixels.clamp(1, CUTOUT_MAX_PIXELS);
    let path = |p: &Path| p.to_string_lossy().into_owned();
    let args: Vec<String> = vec![
        "-l".into(),
        "JavaScript".into(),
        "-e".into(),
        SCRIPT.into(),
        path(&input),
        path(&output),
        path(&answer),
        opts.pick.arg(),
        if opts.crop { "crop" } else { "keep" }.into(),
        region,
        PASSES.into(),
        max.to_string(),
    ];
    let mut run = run.clone();
    if run.timeout == super::TIMEOUT {
        run.timeout = CUTOUT_TIMEOUT;
    }
    if let Err(e) = run.run_narrow("osascript", Path::new(OSASCRIPT), &args, &dir).await {
        return Err(match e {
            PerceiveError::Failed { message, .. } if message.contains("did not finish within") => CutoutError::Input(format!(
                "Background removal of {shown} took longer than {} and was stopped. Give a region around the figure, pick fewer subjects (each makes one full-size file per subject), or make the image smaller first.",
                if run.timeout.as_secs() >= 1 { format!("{} seconds", run.timeout.as_secs()) } else { format!("{} ms", run.timeout.as_millis()) }
            )),
            e => e.into(),
        });
    }
    let bytes = dir.read("osascript", "answer.json", MAX_ANSWER_BYTES).await?;
    let (width, height, subjects, kept, files) = match Answer::parse(&bytes)? {
        Answer::Cut { width, height, subjects, kept, files } => (width, height, subjects, kept, files),
        Answer::Unavailable => return Err(unavailable()),
        Answer::Unreadable => return Err(CutoutError::Input(format!("{shown} could not be read as an image: it is damaged or in a format macOS cannot open."))),
        Answer::TooLarge { width, height } => {
            let mp = |v: u64| format!("{:.0} MP", v as f64 / 1e6);
            return Err(CutoutError::Input(format!(
                "{shown} is {width} x {height} pixels ({}); background removal takes images up to {}. Make it smaller first.",
                mp(width as u64 * height as u64),
                mp(max)
            )));
        }
        Answer::Region { width, height } => {
            let r = opts.region.unwrap_or_default();
            return Err(CutoutError::Input(format!(
                "The region {},{} {}x{} does not fit inside {shown}, which is {width} x {height} pixels. Give x, y, w, h inside the image (each side at least {CUTOUT_MIN_REGION}).",
                r.x, r.y, r.w, r.h
            )));
        }
        Answer::NoSubject => {
            let place = if opts.region.is_some() { "that region of " } else { "" };
            return Err(CutoutError::Input(format!(
                "Vision found no subject in {place}{shown}. Give a region around the figure, or use an image with a clear figure on a plain light background."
            )));
        }
        Answer::Subject { subjects } => {
            let subjects = shift(subjects, opts.region);
            let n = subjects.len();
            let s = if n == 1 { "" } else { "s" };
            return Err(CutoutError::Input(format!("{shown} has {n} subject{s} ({}). Pick numbers from 1 to {n}, or all, largest or each.", subject_list(&subjects))));
        }
        Answer::Write => return Err(CutoutError::Failed("Vision could not write the cut PNG.".into())),
        Answer::Vision(why) => {
            let why = if why.is_empty() { "no reason given".to_string() } else { why };
            return Err(CutoutError::Failed(format!("Vision could not analyse {shown}: {}.", why.trim_end_matches('.'))));
        }
        Answer::Other(e) => return Err(CutoutError::Failed(format!("Vision answered `{e}`."))),
    };
    let (dx, dy) = opts.region.map(|r| (r.x, r.y)).unwrap_or((0, 0));
    let names: Vec<String> = files.iter().map(|(n, _, _)| if matches!(opts.pick, SubjectPick::Each) { format!("out-{n}.png") } else { "out.png".to_string() }).collect();
    // The sizes first, so a result too big to take costs no reading, and the agent learns how to make it smaller.
    let mut total = 0u64;
    for name in &names {
        total = total.saturating_add(tokio::fs::symlink_metadata(dir.file(name)).await.map(|m| m.len()).unwrap_or(0));
    }
    if total > MAX_PNG_BYTES {
        let hint = if opts.crop || matches!(opts.pick, SubjectPick::Each) { "Give a region, pick fewer subjects, or make the image smaller first." } else { "Use crop=true, give a region, or make the image smaller first." };
        return Err(CutoutError::Input(format!(
            "The cut of {shown} would be {} of PNG, over the {} background removal can hand back. {hint}",
            att::human_size(total),
            att::human_size(MAX_PNG_BYTES)
        )));
    }
    let mut pieces = Vec::with_capacity(files.len());
    for ((n, r, part), name) in files.into_iter().zip(names) {
        let png = dir.read("osascript", &name, MAX_PNG_BYTES).await?;
        if !png.starts_with(b"\x89PNG\r\n\x1a\n") {
            return Err(CutoutError::Failed("Vision wrote something that is not a PNG.".into()));
        }
        pieces.push(CutPiece { subject: n, x: r.x.saturating_add(dx), y: r.y.saturating_add(dy), w: r.w, h: r.h, kept: part, png });
    }
    if pieces.is_empty() {
        return Err(CutoutError::Failed("Vision wrote no cut PNG.".into()));
    }
    Ok(Cutout { width, height, subjects: shift(subjects, opts.region), kept_subjects: kept, pieces })
}

/// Read the image at `path` (a regular file, at most [`MAX_CUTOUT_BYTES`]) and [`cut`] it.
pub async fn cut_file(run: &Runner, path: &Path, opts: &CutOptions) -> Result<Cutout, CutoutError> {
    let shown = super::shown_name(path);
    let real = super::input_file(path, &shown, MAX_CUTOUT_BYTES, false)?;
    let bytes = tokio::fs::read(&real).await.map_err(|e| CutoutError::Input(format!("{shown} cannot be opened: {e}")))?;
    cut(run, &bytes, &shown, opts).await
}

/// Subject boxes moved from the region into the whole image.
fn shift(mut subjects: Vec<Subject>, region: Option<Region>) -> Vec<Subject> {
    if let Some(r) = region {
        for s in &mut subjects {
            s.x = s.x.saturating_add(r.x);
            s.y = s.y.saturating_add(r.y);
        }
    }
    subjects
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_script_takes_everything_as_arguments() {
        assert!(!SCRIPT.contains('"'), "the script is a raw string without double quotes");
        assert!(SCRIPT.contains("writeToFileAtomicallyEncodingError(out, false"), "writes stay non-atomic");
        assert!(!SCRIPT.contains("writeToFileAtomically(path, true"));
        assert!(SCRIPT.contains("error: 'unavailable'"));
        assert!(SCRIPT.contains("reading order"));
        // Vision's own error is kept, not taken for "no subject".
        assert!(SCRIPT.contains("performRequestsError($([req]), err)") && SCRIPT.contains("error: 'vision'"));
        assert!(!SCRIPT.contains("performRequestsError($([req]), $())"));
    }

    #[test]
    fn answers_become_plain_results() {
        let a = Answer::parse(br#"{"width":400,"height":300,"subjects":[{"n":1,"x":139,"y":89,"w":122,"h":122,"share":1}],"kept":[1],"files":[{"n":0,"x":0,"y":0,"w":400,"h":300,"kept":0.1}]}"#).unwrap();
        let Answer::Cut { width, height, subjects, kept, files } = a else { panic!("{a:?}") };
        assert_eq!((width, height, kept), (400, 300, vec![1]));
        assert_eq!(subjects[0], Subject { n: 1, x: 139, y: 89, w: 122, h: 122, share: 1.0 });
        assert_eq!(files, vec![(0, Region { x: 0, y: 0, w: 400, h: 300 }, 0.1)]);
        assert_eq!(Answer::parse(br#"{"error":"no_subject"}"#).unwrap(), Answer::NoSubject);
        assert_eq!(Answer::parse(br#"{"error":"too_large","width":6144,"height":10752}"#).unwrap(), Answer::TooLarge { width: 6144, height: 10752 });
        assert_eq!(Answer::parse(br#"{"error":"region","width":10,"height":20}"#).unwrap(), Answer::Region { width: 10, height: 20 });
        assert_eq!(Answer::parse(br#"{"error":"unavailable"}"#).unwrap(), Answer::Unavailable);
        assert_eq!(Answer::parse(br#"{"error":"zzz"}"#).unwrap(), Answer::Other("zzz".into()));
        assert_eq!(Answer::parse(br#"{"error":"vision","message":"The model could not be loaded.\n"}"#).unwrap(), Answer::Vision("The model could not be loaded.".into()));
        assert_eq!(Answer::parse(br#"{"error":"vision"}"#).unwrap(), Answer::Vision(String::new()));
        assert!(matches!(Answer::parse(br#"{"error":"subject","subjects":[{"n":1,"x":0,"y":0,"w":5,"h":5,"share":0.5}]}"#).unwrap(), Answer::Subject { subjects } if subjects.len() == 1));
        assert!(Answer::parse(b"not json").is_err());
        assert_eq!(px(-3.0), 0);
        assert_eq!(px(f64::NAN), 0);
    }

    #[test]
    fn region_offsets_move_boxes_into_the_image() {
        let s = shift(vec![Subject { n: 1, x: 5, y: 6, w: 7, h: 8, share: 1.0 }], Some(Region { x: 100, y: 200, w: 50, h: 50 }));
        assert_eq!((s[0].x, s[0].y, s[0].w), (105, 206, 7));
        assert_eq!(subject_list(&s), "1: 105,206 7x8");
        let c = Cutout { width: 100, height: 100, subjects: vec![], kept_subjects: vec![], pieces: vec![CutPiece { subject: 0, x: 0, y: 0, w: 50, h: 50, kept: 0.5, png: vec![] }] };
        assert!((c.kept(Some(Region { x: 0, y: 0, w: 50, h: 50 })) - 0.125).abs() < 1e-6);
        assert!((c.kept(None) - 0.5).abs() < 1e-6);
    }

    #[test]
    fn errors_read_as_sentences() {
        assert!(unavailable().to_string().starts_with("Background removal is not available on this Mac"));
        assert_eq!(CutoutError::from(PerceiveError::Missing { tool: "osascript" }), unavailable());
        let e = CutoutError::from(PerceiveError::Failed { tool: "osascript", message: "it exited with code 1: execution error: Error: Error: Could not find framework Vision".into() });
        assert_eq!(e, unavailable());
    }
}
