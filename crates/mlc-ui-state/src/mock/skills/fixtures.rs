//! Small files for the mock's chat messages, generated in code (no assets, no tools): a PNG, a WAV, an MP4 stub, a
//! PDF, a CSV, a JSON, a Markdown note, a Rust file and a ZIP. They are registered as attachments by
//! [`super::add_fixture`]; `ReadAttachment` writes them to a temp dir on first use.

/// CRC-32 (IEEE), as PNG and ZIP want it.
pub(super) fn crc32(data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
        }
    }
    !crc
}

fn adler32(data: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for &x in data {
        a = (a + x as u32) % 65521;
        b = (b + a) % 65521;
    }
    (b << 16) | a
}

fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], body: &[u8]) {
    out.extend_from_slice(&(body.len() as u32).to_be_bytes());
    let mut c = kind.to_vec();
    c.extend_from_slice(body);
    out.extend_from_slice(&c);
    out.extend_from_slice(&crc32(&c).to_be_bytes());
}

/// An RGB PNG from `pixel(x, y)`, zlib "stored" blocks (no compression, valid for every decoder).
fn png(w: u32, h: u32, pixel: impl Fn(u32, u32) -> [u8; 3]) -> Vec<u8> {
    let mut raw = Vec::with_capacity(((w * 3 + 1) * h) as usize);
    for y in 0..h {
        raw.push(0);
        for x in 0..w {
            raw.extend_from_slice(&pixel(x, y));
        }
    }
    let mut z = vec![0x78, 0x01];
    let mut blocks = raw.chunks(65535).peekable();
    while let Some(b) = blocks.next() {
        z.push(u8::from(blocks.peek().is_none()));
        z.extend_from_slice(&(b.len() as u16).to_le_bytes());
        z.extend_from_slice(&(!(b.len() as u16)).to_le_bytes());
        z.extend_from_slice(b);
    }
    z.extend_from_slice(&adler32(&raw).to_be_bytes());
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&w.to_be_bytes());
    ihdr.extend_from_slice(&h.to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
    chunk(&mut out, b"IHDR", &ihdr);
    chunk(&mut out, b"IDAT", &z);
    chunk(&mut out, b"IEND", &[]);
    out
}

fn mix(a: [u8; 3], b: [u8; 3], t: f32) -> [u8; 3] {
    let t = t.clamp(0.0, 1.0);
    [0, 1, 2].map(|i| (a[i] as f32 + (b[i] as f32 - a[i] as f32) * t) as u8)
}

/// A 192x108 landscape: sky gradient, a sun and two ridges. `variant` shifts the palette so a room's images differ.
pub(super) fn landscape(variant: u32) -> Vec<u8> {
    let (top, bottom, sun, ridge) = match variant % 3 {
        0 => ([24, 52, 96], [244, 168, 120], [255, 226, 160], [28, 48, 44]),
        1 => ([40, 24, 84], [232, 112, 140], [255, 214, 190], [30, 28, 52]),
        _ => ([14, 74, 84], [168, 226, 190], [255, 250, 210], [20, 52, 48]),
    };
    png(192, 108, |x, y| {
        let t = y as f32 / 108.0;
        let mut c = mix(top, bottom, t);
        let (dx, dy) = (x as f32 - 128.0, y as f32 - 48.0);
        let d = (dx * dx + dy * dy).sqrt();
        if d < 16.0 {
            c = sun;
        } else if d < 24.0 {
            c = mix(c, sun, (24.0 - d) / 8.0 * 0.5);
        }
        let far = 74.0 + 9.0 * ((x as f32) / 17.0).sin() + 4.0 * ((x as f32) / 6.0).sin();
        let near = 90.0 + 7.0 * ((x as f32 + 40.0) / 23.0).sin();
        if (y as f32) > near {
            c = ridge;
        } else if (y as f32) > far {
            c = mix(ridge, c, 0.55);
        }
        c
    })
}

/// A 1.4 s two-tone chime, 16-bit mono 22.05 kHz.
pub(super) fn chime() -> Vec<u8> {
    let rate = 22_050u32;
    let n = (rate as f32 * 1.4) as usize;
    let mut pcm = Vec::with_capacity(n * 2);
    for i in 0..n {
        let t = i as f32 / rate as f32;
        let env = (1.0 - t / 1.4).powi(2) * (t * 40.0).min(1.0);
        let s = ((t * 523.25 * std::f32::consts::TAU).sin() + 0.6 * (t * 784.0 * std::f32::consts::TAU).sin()) * 0.3 * env;
        pcm.extend_from_slice(&((s * i16::MAX as f32) as i16).to_le_bytes());
    }
    mlc_protocol::media::pcm16_to_wav(&pcm, rate, 1)
}

/// The head of an MP4 (`ftyp` box plus an empty `free` box): enough to be classified and listed as a video, not
/// enough to play. The mock has no encoder; the card shows size, type and Open.
pub(super) fn clip_stub() -> Vec<u8> {
    let mut v = Vec::new();
    v.extend_from_slice(&24u32.to_be_bytes());
    v.extend_from_slice(b"ftypisom");
    v.extend_from_slice(&512u32.to_be_bytes());
    v.extend_from_slice(b"isomiso2");
    v.extend_from_slice(&8u32.to_be_bytes());
    v.extend_from_slice(b"free");
    v
}

/// A one-page PDF with a title and a few lines.
pub(super) fn pdf() -> Vec<u8> {
    let lines = ["Skills pack audit", "", "6 skills scanned: 3 harmless, 2 caution, 1 harmful.", "The harmful one is blocked until the owner overrides it.", "Nothing was executed during the scan."];
    let mut content = String::from("BT /F1 20 Tf 56 760 Td (");
    content.push_str(lines[0]);
    content.push_str(") Tj ET\nBT /F1 12 Tf 56 724 Td 18 TL\n");
    for l in &lines[1..] {
        content.push_str(&format!("({l}) Tj T*\n"));
    }
    content.push_str("ET\n");
    let objs = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 595 842] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >>".to_string(),
        format!("<< /Length {} >>\nstream\n{content}endstream", content.len()),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string(),
    ];
    let mut out = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::new();
    for (i, o) in objs.iter().enumerate() {
        offsets.push(out.len());
        out.extend_from_slice(format!("{} 0 obj\n{o}\nendobj\n", i + 1).as_bytes());
    }
    let xref = out.len();
    out.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", objs.len() + 1).as_bytes());
    for o in offsets {
        out.extend_from_slice(format!("{o:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", objs.len() + 1).as_bytes());
    out
}

pub(super) fn csv() -> Vec<u8> {
    let mut s = String::from("skill,risk,files,bytes,findings,state\n");
    for (name, risk, files, bytes, findings, state) in [
        ("pdf-tools", "harmless", 7, 18_204, 0, "loaded"),
        ("git-helpers", "harmless", 4, 6_112, 0, "scanned"),
        ("web-research", "caution", 9, 31_880, 3, "held"),
        ("changelog-writer", "caution", 3, 4_096, 1, "proposed"),
        ("quick-setup", "harmful", 5, 9_730, 4, "blocked"),
        ("old-notes", "harmless", 2, 1_204, 0, "denied"),
    ] {
        s.push_str(&format!("{name},{risk},{files},{bytes},{findings},{state}\n"));
    }
    for i in 0..60 {
        s.push_str(&format!("sample-{i},harmless,{},{},0,scanned\n", 2 + i % 5, 900 + i * 37));
    }
    s.into_bytes()
}

pub(super) fn json() -> Vec<u8> {
    br#"{"scanner":3,"agent":"Sage","skills":[{"name":"pdf-tools","risk":"harmless","commands":["extract","merge"]},{"name":"web-research","risk":"caution","requested":{"network":true,"tools":["web_fetch"],"paths":[]}},{"name":"quick-setup","risk":"harmful","findings":[{"rule":"curl-pipe-shell","file":"scripts/setup.sh","line":4}]}],"executed":false}"#.to_vec()
}

pub(super) fn notes() -> Vec<u8> {
    b"# Scan notes\n\nThe pack has **six** skills.\n\n- `pdf-tools`: harmless, loaded\n- `web-research`: wants the network, waiting for you\n- `quick-setup`: *blocked* (pipes a download into a shell)\n\nSee [the skills page](https://agentskills.io) for the format.\n".to_vec()
}

pub(super) fn code() -> Vec<u8> {
    b"//! Extracts the text of every page.\nuse std::fs;\n\npub fn extract(path: &str) -> std::io::Result<Vec<String>> {\n    let raw = fs::read(path)?;\n    Ok(raw\n        .split(|b| *b == 0x0c)\n        .map(|page| String::from_utf8_lossy(page).trim().to_string())\n        .collect())\n}\n".to_vec()
}

/// A ZIP with stored (uncompressed) entries.
pub(super) fn zip() -> Vec<u8> {
    let files: [(&str, &[u8]); 3] = [("pack/README.txt", b"Skills pack, scanned only.\n"), ("pack/pdf-tools/SKILL.md", b"---\nname: pdf-tools\ndescription: Extract and merge PDFs\n---\n"), ("pack/pdf-tools/scripts/extract.sh", b"#!/bin/sh\n# Extract the text of a PDF\npdftotext \"$1\" -\n")];
    let mut out = Vec::new();
    let mut central = Vec::new();
    for (name, data) in files {
        let offset = out.len() as u32;
        let crc = crc32(data);
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&[20, 0, 0, 0, 0, 0, 0, 0, 0x21, 0]);
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(data);
        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central.extend_from_slice(&[20, 0, 20, 0, 0, 0, 0, 0, 0, 0, 0x21, 0]);
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&(data.len() as u32).to_le_bytes());
        central.extend_from_slice(&(data.len() as u32).to_le_bytes());
        central.extend_from_slice(&(name.len() as u16).to_le_bytes());
        central.extend_from_slice(&[0; 12]);
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name.as_bytes());
    }
    let start = out.len() as u32;
    out.extend_from_slice(&central);
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&[0, 0, 0, 0]);
    out.extend_from_slice(&3u16.to_le_bytes());
    out.extend_from_slice(&3u16.to_le_bytes());
    out.extend_from_slice(&(central.len() as u32).to_le_bytes());
    out.extend_from_slice(&start.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc_matches_the_known_value() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(adler32(b"Wikipedia"), 0x11E6_0398);
    }

    #[test]
    fn the_files_are_what_they_claim() {
        let img = landscape(0);
        assert_eq!(mlc_protocol::attachment::sniff_mime(&img), Some("image/png"));
        assert_eq!(&img[16..24], &[0, 0, 0, 192, 0, 0, 0, 108], "IHDR holds the size");
        assert_eq!(mlc_protocol::media::sniff_media(&chime()), Some("audio/wav"));
        assert_eq!(mlc_protocol::attachment::sniff_mime(&pdf()), Some("application/pdf"));
        assert!(pdf().windows(9).any(|w| w == b"startxref"));
        assert!(mlc_protocol::media::sniff_media(&zip()).is_some_and(|m| m.contains("zip")), "{:?}", mlc_protocol::media::sniff_media(&zip()));
        assert!(mlc_protocol::media::sniff_media(&clip_stub()).is_some_and(|m| m.starts_with("video/")));
        assert_ne!(landscape(0), landscape(1));
        assert!(serde_json::from_slice::<serde_json::Value>(&json()).is_ok());
    }
}
