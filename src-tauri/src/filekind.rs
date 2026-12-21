//! One content-first File kind classifier (ADR 0020).
//!
//! Every lane that shows a file — workdir browser, diff sides, SSH device
//! workspace, Host daemon, Machine files — asks this module what a file
//! *is*; none keeps its own extension table or NUL sniff. Detection is
//! content-first: magic bytes, then content checks (BOM-aware text), and
//! only then the file extension as a hint. The answer is an extensible
//! [`FileKind`] plus a truthful MIME type that travel together on the
//! wire, so a Client picks a renderer without classifying anything.
//!
//! The kind names the *renderer* and the MIME names the *content*: a TIFF
//! is `image/tiff` but kind [`FileKind::Binary`], because no renderer in
//! this build decodes it and the fallback preview shows the MIME instead.

use std::path::Path;

use serde::{Deserialize, Serialize};
use ts_rs::TS;

/// Leading bytes a head-only classification examines. The deepest magic
/// is tar's `ustar` at offset 257; the rest is text-probe runway.
pub const SNIFF_LEN: usize = 8192;

/// Most bytes any lane ships for one preview (ADR 0020): the in-process
/// engine, SSH devices, Host daemons and Machine files all share it. A
/// bigger file gets metadata plus a bounded hex prefix instead.
pub const PREVIEW_MAX_BYTES: u64 = 32 * 1024 * 1024;

/// MIME reported for every [`FileKind::Symlink`] verdict: a link has no
/// content type of its own, only its target text.
pub const SYMLINK_MIME: &str = "inode/symlink";

/// Legacy extension hint behind `FileDiff::is_image`, for callers that
/// only need to *exclude* probable images (AI text budgets) without
/// classifying content; `repo_blob_info` is the truth for rendering.
const IMAGE_EXTENSIONS: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "webp", "bmp", "svg", "ico", "avif",
];

pub fn has_image_extension(path: &str) -> bool {
    Path::new(path)
        .extension()
        .map(|ext| IMAGE_EXTENSIONS.contains(&ext.to_ascii_lowercase().to_string_lossy().as_ref()))
        .unwrap_or(false)
}

/// File kind: which renderer previews the file (`repo_stat_file`,
/// `repo_blob_info`, Machine files stat). Serialized in kebab-case.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, TS)]
#[ts(export)]
#[serde(rename_all = "kebab-case")]
pub enum FileKind {
    /// Valid UTF-8 text (a UTF-8 BOM is allowed) — the only editable kind.
    Text,
    /// Text whose extension says Markdown: sanitized preview, edited as text.
    Markdown,
    /// A raster the webview decodes natively (PNG/JPEG/GIF/WebP/BMP/ICO/AVIF).
    Image,
    /// SVG: rendered through a blob `<img>` only, with a source toggle.
    Svg,
    Pdf,
    /// An audio container for the native `<audio>` element.
    Audio,
    /// A video container for the native `<video>` element.
    Video,
    /// A web font (WOFF/WOFF2/TTF/OTF/TTC): FontFace sample preview.
    Font,
    /// A container archive (zip/tar/gzip/…): no browsing, fallback preview.
    Archive,
    /// A symbolic link: target card, never auto-followed.
    Symlink,
    /// Anything else — non-UTF-8 bytes, HEIC/TIFF, formats without a
    /// renderer: hex fallback preview.
    Binary,
    /// Content that could not be examined (over the preview cap) or a
    /// kind this build does not know (sent by a newer peer): fallback.
    Other,
}

/// Hand-written so a kind this build has never heard of deserializes to
/// [`FileKind::Other`] instead of failing (serde's `#[serde(other)]` says
/// the same thing, but ts-rs cannot parse that attribute and warns).
impl<'de> Deserialize<'de> for FileKind {
    fn deserialize<D: serde::Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        use FileKind::*;
        let tag = String::deserialize(de)?;
        Ok(match tag.as_str() {
            "text" => Text,
            "markdown" => Markdown,
            "image" => Image,
            "svg" => Svg,
            "pdf" => Pdf,
            "audio" => Audio,
            "video" => Video,
            "font" => Font,
            "archive" => Archive,
            "symlink" => Symlink,
            "binary" => Binary,
            _ => Other,
        })
    }
}

/// A classifier verdict: the renderer kind and the content's MIME type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Classified {
    pub kind: FileKind,
    pub mime: &'static str,
}

/// Classify content. `head` is the file's leading bytes (at most
/// [`SNIFF_LEN`] are examined); `complete` says whether `head` is the
/// entire file, which decides how a multibyte sequence cut at the end is
/// read; `path` supplies the extension hint.
pub fn classify(head: &[u8], complete: bool, path: &Path) -> Classified {
    let buf = &head[..head.len().min(SNIFF_LEN)];
    let complete = complete && buf.len() == head.len();
    let ext = extension(path);
    classify_buf(buf, complete, ext.as_deref())
}

fn classify_buf(buf: &[u8], complete: bool, ext: Option<&str>) -> Classified {
    use FileKind::*;
    let c = |kind, mime| Classified { kind, mime };

    // Byte-order marks are content: a marked UTF-16 file is text.
    if buf.starts_with(&[0xFF, 0xFE, 0, 0]) || buf.starts_with(&[0, 0, 0xFE, 0xFF]) {
        // UTF-32: no read-only decoder for it in this cut.
        return c(Binary, "text/plain; charset=utf-32");
    }
    let utf16 = if buf.starts_with(&[0xFF, 0xFE]) {
        Some("text/plain; charset=utf-16le")
    } else if buf.starts_with(&[0xFE, 0xFF]) {
        Some("text/plain; charset=utf-16be")
    } else {
        None
    };
    if let Some(mime) = utf16 {
        return c(Text, mime);
    }
    // A UTF-8 BOM is part of the text, not a magic number.
    let body = buf.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(buf);

    if infer::archive::is_pdf(body) {
        return c(Pdf, "application/pdf");
    }
    if let Some(found) = sniff_image(body) {
        return found;
    }
    if sniff_svg(body) {
        return c(Svg, "image/svg+xml");
    }
    if let Some(found) = sniff_font(body) {
        return found;
    }
    if let Some(found) = sniff_isobmff(body) {
        return found;
    }
    if let Some(found) = sniff_av(body) {
        return found;
    }
    if let Some(found) = sniff_archive(body, ext) {
        return found;
    }
    if let Some(mime) = executable_mime(body) {
        return c(Binary, mime);
    }

    if is_utf8_text(body, complete) {
        if is_markdown(ext) {
            c(Markdown, "text/markdown")
        } else {
            c(Text, text_mime(ext))
        }
    } else {
        c(Binary, "application/octet-stream")
    }
}

// -- Content checks -------------------------------------------------------------

/// UTF-8 validity of a text candidate. A NUL byte means binary (git's
/// own rule). When `head` is a sample, a multibyte sequence cut by the
/// sample boundary is not evidence of binary content.
fn is_utf8_text(buf: &[u8], complete: bool) -> bool {
    if buf.contains(&0) {
        return false;
    }
    match std::str::from_utf8(buf) {
        Ok(_) => true,
        Err(err) => !complete && err.error_len().is_none(),
    }
}

/// SVG is XML text, so it has no magic bytes: after an optional XML
/// declaration, comments and DOCTYPE, the root element must be `<svg`.
fn sniff_svg(buf: &[u8]) -> bool {
    let Ok(mut s) = std::str::from_utf8(buf) else {
        return false;
    };
    s = s.strip_prefix('\u{feff}').unwrap_or(s);
    loop {
        s = s.trim_start();
        if let Some(rest) = s.strip_prefix("<?") {
            let Some(end) = rest.find("?>") else {
                return false;
            };
            s = &rest[end + 2..];
        } else if let Some(rest) = s.strip_prefix("<!--") {
            let Some(end) = rest.find("-->") else {
                return false;
            };
            s = &rest[end + 3..];
        } else if let Some(rest) = s.strip_prefix("<!") {
            // DOCTYPE: its internal subset may contain `>` inside `[...]`.
            let mut depth = 0usize;
            let mut end = None;
            for (i, ch) in rest.char_indices() {
                match ch {
                    '[' => depth += 1,
                    ']' => depth = depth.saturating_sub(1),
                    '>' if depth == 0 => {
                        end = Some(i);
                        break;
                    }
                    _ => {}
                }
            }
            let Some(end) = end else {
                return false;
            };
            s = &rest[end + 1..];
        } else {
            break;
        }
    }
    match s.strip_prefix("<svg") {
        Some(rest) => {
            rest.is_empty()
                || rest.starts_with(|ch: char| ch.is_whitespace() || ch == '>' || ch == '/')
        }
        None => false,
    }
}

fn sniff_image(buf: &[u8]) -> Option<Classified> {
    let c = |kind, mime| Classified { kind, mime };
    use FileKind::*;
    if infer::image::is_png(buf) {
        Some(c(Image, "image/png"))
    } else if infer::image::is_jpeg(buf) {
        Some(c(Image, "image/jpeg"))
    } else if infer::image::is_gif(buf) {
        Some(c(Image, "image/gif"))
    } else if infer::image::is_webp(buf) {
        Some(c(Image, "image/webp"))
    } else if infer::image::is_bmp(buf) {
        Some(c(Image, "image/bmp"))
    } else if infer::image::is_ico(buf) || buf.starts_with(&[0, 0, 2, 0]) {
        Some(c(Image, "image/x-icon"))
    } else if infer::image::is_avif(buf) {
        Some(c(Image, "image/avif"))
    } else if infer::image::is_tiff(buf) {
        Some(c(Binary, "image/tiff"))
    } else if infer::image::is_heif(buf) {
        Some(c(Binary, "image/heic"))
    } else if infer::image::is_jxl(buf) {
        Some(c(Binary, "image/jxl"))
    } else if infer::image::is_psd(buf) {
        Some(c(Binary, "image/vnd.adobe.photoshop"))
    } else {
        None
    }
}

fn sniff_font(buf: &[u8]) -> Option<Classified> {
    let c = |mime| Classified {
        kind: FileKind::Font,
        mime,
    };
    if infer::font::is_woff(buf) {
        Some(c("font/woff"))
    } else if infer::font::is_woff2(buf) {
        Some(c("font/woff2"))
    } else if buf.starts_with(b"ttcf") {
        Some(c("font/collection"))
    } else if infer::font::is_ttf(buf) {
        Some(c("font/ttf"))
    } else if infer::font::is_otf(buf) {
        Some(c("font/otf"))
    } else {
        None
    }
}

/// ISO base media file format: every `ftyp` box splits by brand into
/// AVIF (a still image), HEIF, M4A audio, QuickTime, 3GPP or MP4 video.
fn sniff_isobmff(buf: &[u8]) -> Option<Classified> {
    if buf.len() < 12 || &buf[4..8] != b"ftyp" {
        return None;
    }
    let c = |kind, mime| Classified { kind, mime };
    let box_len = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
    let end = box_len.min(buf.len()).max(16);
    let brand_at = |i: usize| buf.get(i..i + 4);
    let has = |brand: &[u8]| {
        brand_at(8) == Some(brand)
            || (16..end.saturating_sub(3))
                .step_by(4)
                .any(|i| brand_at(i) == Some(brand))
    };
    // Image sequences (`avis`) stay an image: `<img>` shows the first frame.
    if ["avif", "avis"].iter().any(|b| has(b.as_bytes())) {
        return Some(c(FileKind::Image, "image/avif"));
    }
    if [
        "heic", "heix", "hevc", "hevx", "heim", "heis", "hevm", "hevs", "mif1", "msf1",
    ]
    .iter()
    .any(|b| has(b.as_bytes()))
    {
        return Some(c(FileKind::Binary, "image/heic"));
    }
    if has(b"M4A ") || has(b"M4B ") {
        return Some(c(FileKind::Audio, "audio/mp4"));
    }
    if has(b"qt  ") {
        return Some(c(FileKind::Video, "video/quicktime"));
    }
    if ["3gp4", "3gp5", "3gp6", "3gp7", "3g2a"]
        .iter()
        .any(|b| has(b.as_bytes()))
    {
        return Some(c(FileKind::Video, "video/3gpp"));
    }
    Some(c(FileKind::Video, "video/mp4"))
}

fn sniff_av(buf: &[u8]) -> Option<Classified> {
    let c = |kind, mime| Classified { kind, mime };
    use FileKind::*;
    let ogg = || {
        let window = &buf[..buf.len().min(64)];
        // The identification header follows the first page header
        // (`OggS` + 22 bytes + segment table); `vorbis`/`OpusHead`/`FLAC`
        // are audio, `theora` is video.
        let video = window.windows(6).any(|w| w == b"theora".as_slice());
        Some(if video {
            c(Video, "video/ogg")
        } else {
            c(Audio, "audio/ogg")
        })
    };
    if infer::audio::is_mp3(buf) {
        Some(c(Audio, "audio/mpeg"))
    } else if infer::audio::is_wav(buf) {
        Some(c(Audio, "audio/wav"))
    } else if infer::audio::is_aac(buf) {
        Some(c(Audio, "audio/aac"))
    } else if infer::audio::is_aiff(buf) {
        Some(c(Audio, "audio/aiff"))
    } else if infer::audio::is_flac(buf) {
        Some(c(Audio, "audio/flac"))
    } else if buf.starts_with(b"OggS") {
        ogg()
    } else if infer::video::is_webm(buf) {
        Some(c(Video, "video/webm"))
    } else if infer::video::is_mkv(buf) {
        Some(c(Video, "video/x-matroska"))
    } else if infer::video::is_avi(buf) {
        Some(c(Video, "video/x-msvideo"))
    } else if infer::video::is_mpeg(buf) {
        Some(c(Video, "video/mpeg"))
    } else if infer::video::is_flv(buf) {
        Some(c(Video, "video/x-flv"))
    } else if infer::audio::is_midi(buf) {
        // No native `<audio>` decoder.
        Some(c(Binary, "audio/midi"))
    } else {
        None
    }
}

/// The verdict for a zip container by extension: office/OpenDocument and
/// other zip-based formats are `Binary` with their specific MIME (there
/// is no archive browsing for them), a plain zip is an `Archive`. Shared
/// by the content sniffer and the over-cap extension guess so the two
/// tables cannot diverge.
fn zip_format_classified(ext: Option<&str>) -> Classified {
    let c = |kind, mime| Classified { kind, mime };
    use FileKind::*;
    match ext {
        Some("docx" | "docm" | "dotx" | "dotm") => c(
            Binary,
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        ),
        Some("xlsx" | "xlsm" | "xltm" | "xltx") => c(
            Binary,
            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        ),
        Some("pptx" | "pptm" | "potx" | "potm" | "ppsx" | "sldx") => c(
            Binary,
            "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        ),
        Some("odt") => c(Binary, "application/vnd.oasis.opendocument.text"),
        Some("ods") => c(Binary, "application/vnd.oasis.opendocument.spreadsheet"),
        Some("odp") => c(Binary, "application/vnd.oasis.opendocument.presentation"),
        Some("epub") => c(Binary, "application/epub+zip"),
        Some("jar" | "war" | "ear") => c(Binary, "application/java-archive"),
        Some("apk") => c(Binary, "application/vnd.android.package-archive"),
        _ => c(Archive, "application/zip"),
    }
}

/// Archives get a kind (the fallback preview labels them); a zip whose
/// extension names a known zip-based format keeps that MIME instead.
fn sniff_archive(buf: &[u8], ext: Option<&str>) -> Option<Classified> {
    let c = |kind, mime| Classified { kind, mime };
    use FileKind::*;
    if infer::archive::is_zip(buf) {
        return Some(zip_format_classified(ext));
    }
    if infer::archive::is_tar(buf) {
        return Some(c(Archive, "application/x-tar"));
    }
    if infer::archive::is_gz(buf) {
        return Some(c(Archive, "application/gzip"));
    }
    if infer::archive::is_bz2(buf) {
        return Some(c(Archive, "application/x-bzip2"));
    }
    if infer::archive::is_xz(buf) {
        return Some(c(Archive, "application/x-xz"));
    }
    if infer::archive::is_7z(buf) {
        return Some(c(Archive, "application/x-7z-compressed"));
    }
    if infer::archive::is_rar(buf) {
        return Some(c(Archive, "application/vnd.rar"));
    }
    if buf.starts_with(&[0x28, 0xB5, 0x2F, 0xFD]) {
        return Some(c(Archive, "application/zstd"));
    }
    None
}

fn executable_mime(buf: &[u8]) -> Option<&'static str> {
    if infer::app::is_wasm(buf) {
        Some("application/wasm")
    } else if infer::app::is_elf(buf) {
        Some("application/x-elf")
    } else if infer::app::is_exe(buf) {
        Some("application/vnd.microsoft.portable-executable")
    } else if infer::app::is_mach(buf) {
        Some("application/x-mach-binary")
    } else if buf.starts_with(b"SQLite format 3\0") {
        Some("application/vnd.sqlite3")
    } else {
        None
    }
}

// -- Extension hints -------------------------------------------------------------

/// Markdown extensions — the one list every lane shares (the Files
/// browser and the diff viewer used to disagree on `mdx`).
const MARKDOWN_EXTENSIONS: &[&str] = &["md", "markdown", "mdown", "mkd", "mdx"];

fn extension(path: &Path) -> Option<String> {
    path.extension()
        .map(|ext| ext.to_string_lossy().to_ascii_lowercase())
}

fn is_markdown(ext: Option<&str>) -> bool {
    ext.is_some_and(|ext| MARKDOWN_EXTENSIONS.contains(&ext))
}

/// MIME for text content, refined by extension where the webview or the
/// fallback preview cares; everything text-like is `text/plain`.
fn text_mime(ext: Option<&str>) -> &'static str {
    match ext {
        Some("json" | "jsonc" | "map" | "webmanifest") => "application/json",
        Some("html" | "htm") => "text/html",
        Some("css") => "text/css",
        Some("csv" | "tsv") => "text/csv",
        Some("xml") => "text/xml",
        Some("yaml" | "yml") => "application/yaml",
        _ => "text/plain",
    }
}

/// Verdict for content that cannot be examined (a blob over the preview
/// cap): the extension is all there is, so only formats that have a magic
/// number are claimed — a name alone never makes something text.
pub fn classify_unreadable(path: &Path) -> Classified {
    let c = |kind, mime| Classified { kind, mime };
    use FileKind::*;
    match extension(path).as_deref() {
        Some("pdf") => c(Pdf, "application/pdf"),
        Some("png" | "apng") => c(Image, "image/png"),
        Some("jpg" | "jpeg" | "jfif") => c(Image, "image/jpeg"),
        Some("gif") => c(Image, "image/gif"),
        Some("webp") => c(Image, "image/webp"),
        Some("bmp") => c(Image, "image/bmp"),
        Some("ico" | "cur") => c(Image, "image/x-icon"),
        Some("avif") => c(Image, "image/avif"),
        Some("svg") => c(Svg, "image/svg+xml"),
        Some("mp3") => c(Audio, "audio/mpeg"),
        Some("wav") => c(Audio, "audio/wav"),
        Some("flac") => c(Audio, "audio/flac"),
        Some("ogg" | "opus" | "oga") => c(Audio, "audio/ogg"),
        Some("m4a") => c(Audio, "audio/mp4"),
        Some("aac") => c(Audio, "audio/aac"),
        Some("mp4" | "m4v") => c(Video, "video/mp4"),
        Some("webm") => c(Video, "video/webm"),
        Some("mov") => c(Video, "video/quicktime"),
        Some("mkv") => c(Video, "video/x-matroska"),
        Some("woff") => c(Font, "font/woff"),
        Some("woff2") => c(Font, "font/woff2"),
        Some("ttf") => c(Font, "font/ttf"),
        Some("otf") => c(Font, "font/otf"),
        Some("ttc") => c(Font, "font/collection"),
        Some(
            "zip" | "jar" | "war" | "ear" | "apk" | "epub" | "odt" | "ods" | "odp" | "docx"
            | "docm" | "dotx" | "dotm" | "xlsx" | "xlsm" | "xltm" | "xltx" | "pptx" | "pptm"
            | "potx" | "potm" | "ppsx" | "sldx",
        ) => zip_format_classified(extension(path).as_deref()),
        Some("tar") => c(Archive, "application/x-tar"),
        Some("gz" | "tgz") => c(Archive, "application/gzip"),
        Some("bz2" | "tbz2") => c(Archive, "application/x-bzip2"),
        Some("xz" | "txz") => c(Archive, "application/x-xz"),
        Some("7z") => c(Archive, "application/x-7z-compressed"),
        Some("rar") => c(Archive, "application/vnd.rar"),
        Some("zst") => c(Archive, "application/zstd"),
        _ => c(Other, "application/octet-stream"),
    }
}

// -- Disk helper -----------------------------------------------------------------

/// Verdict for content of known `size` from its leading `head` bytes —
/// the rule every lane shares: over the preview cap only the extension
/// speaks ([`classify_unreadable`]), because the body is never shipped
/// whole and nothing may be promised about editing it.
pub fn classify_sized(head: &[u8], size: u64, path: &Path) -> Classified {
    if size > PREVIEW_MAX_BYTES {
        classify_unreadable(path)
    } else {
        classify(head, head.len() as u64 == size, path)
    }
}

/// Read at most [`SNIFF_LEN`] leading bytes of an open file.
pub fn read_head<R: std::io::Read>(reader: &mut R) -> std::io::Result<Vec<u8>> {
    let mut buf = vec![0u8; SNIFF_LEN];
    let mut read = 0usize;
    loop {
        match reader.read(&mut buf[read..]) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                read += n;
                if read >= SNIFF_LEN {
                    break;
                }
            }
        }
    }
    buf.truncate(read);
    Ok(buf)
}

/// Classify a regular file on disk: its leading bytes when it fits the
/// preview cap, its name alone when it does not. Returns the verdict and
/// the file size.
pub fn classify_file(path: &Path) -> std::io::Result<(Classified, u64)> {
    let mut file = std::fs::File::open(path)?;
    let size = file.metadata()?.len();
    if size > PREVIEW_MAX_BYTES {
        return Ok((classify_unreadable(path), size));
    }
    let head = read_head(&mut file)?;
    Ok((classify_sized(&head, size, path), size))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kind(head: &[u8], complete: bool, path: &str) -> Classified {
        classify(head, complete, Path::new(path))
    }

    fn text(head: &[u8], path: &str) -> Classified {
        kind(head, true, path)
    }

    #[test]
    fn magic_bytes_outrank_the_extension() {
        // A PNG stored under a text name is still an image…
        let png = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR";
        assert_eq!(text(png, "notes.txt").kind, FileKind::Image);
        assert_eq!(text(png, "notes.txt").mime, "image/png");
        // …and a text file stored under an image name is text, not an image.
        assert_eq!(text(b"hello", "photo.PNG").kind, FileKind::Text);
        // Bytes that are neither a known format nor text are binary
        // whatever the name claims (the old classifier said "image").
        assert_eq!(text(&[0x00, 0x01], "photo.png").kind, FileKind::Binary);
    }

    #[test]
    fn text_is_valid_utf8_only() {
        assert_eq!(text(b"fn main() {}\n", "main.rs").kind, FileKind::Text);
        assert_eq!(text(b"caf\xc3\xa9", "a.txt").kind, FileKind::Text);
        // Invalid UTF-8 is binary/hex, never lossy-editable text.
        assert_eq!(text(b"caf\xe9", "latin.txt").kind, FileKind::Binary);
        assert_eq!(text(&[0x00, 0x01], "a.txt").kind, FileKind::Binary);
        // A NUL anywhere in the examined bytes means binary (git's rule).
        let nul = vec![b'a'; 4096].into_iter().chain([0]).collect::<Vec<_>>();
        assert_eq!(text(&nul, "a.txt").kind, FileKind::Binary);
        assert_eq!(text(b"", "empty.txt").kind, FileKind::Text);
    }

    #[test]
    fn a_multibyte_sequence_cut_by_the_sample_boundary_is_not_binary() {
        // "é" cut in the middle: complete content → invalid; a head
        // sample → the cut is the boundary's fault, not the file's.
        let complete = text(b"caf\xc3", "a.txt");
        assert_eq!(complete.kind, FileKind::Binary);
        let sample = kind(b"caf\xc3", false, "a.txt");
        assert_eq!(sample.kind, FileKind::Text);
        // A genuinely invalid byte inside a sample is still binary.
        assert_eq!(kind(b"caf\xe9xyz", false, "a.txt").kind, FileKind::Binary);
    }

    #[test]
    fn byte_order_marks_decide_the_charset() {
        let le = kind(&[0xFF, 0xFE, b'h', 0, b'i', 0], true, "note.md");
        assert_eq!(le.kind, FileKind::Text);
        assert_eq!(le.mime, "text/plain; charset=utf-16le");
        let be = kind(&[0xFE, 0xFF, 0, b'h', 0, b'i'], true, "note.txt");
        assert_eq!(be.kind, FileKind::Text);
        assert_eq!(be.mime, "text/plain; charset=utf-16be");
        // UTF-8 BOM is plain text.
        let bom = [0xEF, 0xBB, 0xBF, b'h', b'i'];
        assert_eq!(text(&bom, "a.txt").kind, FileKind::Text);
        assert_eq!(text(&bom, "a.txt").mime, "text/plain");
        // UTF-32 has no read-only decoder in this cut: binary.
        assert_eq!(
            text(&[0xFF, 0xFE, 0, 0, b'h', 0, 0, 0], "a.txt").kind,
            FileKind::Binary
        );
    }

    #[test]
    fn markdown_is_the_one_shared_extension_list() {
        for name in [
            "README.md",
            "README.MD",
            "notes.markdown",
            "notes.mdown",
            "notes.mkd",
            "notes.mdx",
        ] {
            assert_eq!(text(b"# hi", name).kind, FileKind::Markdown, "{name}");
            assert_eq!(text(b"# hi", name).mime, "text/markdown");
        }
        assert_eq!(text(b"# hi", "notes.txt").kind, FileKind::Text);
        assert_eq!(text(b"", "README.md").kind, FileKind::Markdown);
    }

    #[test]
    fn text_mime_is_refined_by_extension() {
        assert_eq!(text(b"{}", "a.json").mime, "application/json");
        assert_eq!(text(b"<p>", "a.html").mime, "text/html");
        assert_eq!(text(b"a: 1", "a.yaml").mime, "application/yaml");
        assert_eq!(text(b"x", "a.rs").mime, "text/plain");
    }

    #[test]
    fn svg_is_sniffed_from_its_root_element() {
        let cases: [&[u8]; 4] = [
            b"<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>",
            b"  \n<svg/>",
            b"<?xml version=\"1.0\"?>\n<!-- c -->\n<svg viewBox=\"0 0 1 1\">",
            b"\xEF\xBB\xBF<?xml version=\"1.0\" encoding=\"UTF-8\"?><!DOCTYPE svg PUBLIC \"-//W3C//DTD SVG 1.1//EN\" \"http://www.w3.org/Graphics/SVG/1.1/DTD/svg11.dtd\" [ <!ENTITY x \"y\"> ]><svg>",
        ];
        for svg in cases {
            let found = text(svg, "logo.txt");
            assert_eq!(
                found.kind,
                FileKind::Svg,
                "{}",
                String::from_utf8_lossy(svg)
            );
            assert_eq!(found.mime, "image/svg+xml");
        }
        // An element that merely starts with "svg", or another XML root.
        assert_eq!(text(b"<svgx/>", "a.xml").kind, FileKind::Text);
        assert_eq!(text(b"<html><svg/></html>", "a.xml").kind, FileKind::Text);
        assert_eq!(text(b"<g/>", "a.svg").kind, FileKind::Text);
    }

    #[test]
    fn documents_audio_video_and_fonts_are_content_detected() {
        let pdf = b"%PDF-1.7\n%\xe2\xe3\xcf\xd3\n1 0 obj";
        assert_eq!(text(pdf, "spec.pdf").kind, FileKind::Pdf);
        // A PDF whose first bytes carry no NUL used to open as text.
        assert_eq!(text(b"%PDF-1.4 hello", "spec.txt").kind, FileKind::Pdf);

        let ftyp = |brand: &[u8; 4], compat: &[&[u8; 4]]| -> Vec<u8> {
            let len = (16 + 4 * compat.len()) as u32;
            let mut v = len.to_be_bytes().to_vec();
            v.extend_from_slice(b"ftyp");
            v.extend_from_slice(brand);
            v.extend_from_slice(&[0, 0, 0, 0]);
            for c in compat {
                v.extend_from_slice(*c);
            }
            v.extend_from_slice(&[0; 240]);
            v
        };
        let ogg = |header: &[u8]| -> Vec<u8> {
            let mut v = b"OggS".to_vec();
            v.extend_from_slice(&[0; 24]);
            v.extend_from_slice(header);
            v
        };
        let avif = ftyp(b"avif", &[b"mif1", b"miaf"]);
        assert_eq!(text(&avif, "x.bin").kind, FileKind::Image);
        assert_eq!(text(&avif, "x.bin").mime, "image/avif");
        let heic = ftyp(b"heic", &[b"mif1"]);
        assert_eq!(text(&heic, "IMG_0001.HEIC").kind, FileKind::Binary);
        assert_eq!(text(&heic, "IMG_0001.HEIC").mime, "image/heic");
        let m4a = ftyp(b"M4A ", &[b"isom", b"mp42"]);
        assert_eq!(text(&m4a, "x.bin").kind, FileKind::Audio);
        let mov = ftyp(b"qt  ", &[]);
        assert_eq!(text(&mov, "clip.mov").mime, "video/quicktime");
        let mp4 = ftyp(b"isom", &[b"iso2", b"avc1", b"mp41"]);
        assert_eq!(text(&mp4, "clip.txt").kind, FileKind::Video);
        assert_eq!(text(&mp4, "clip.txt").mime, "video/mp4");
        assert_eq!(text(&mp4, "clip.txt").kind, FileKind::Video);

        let mut webm = vec![0x1a, 0x45, 0xdf, 0xa3];
        webm.extend_from_slice(&[0x42, 0x82, 0x84, b'w', b'e', b'b', b'm']);
        webm.extend(std::iter::repeat_n(0, 250));
        assert_eq!(text(&webm, "clip.bin").mime, "video/webm");
        let mut mkv = vec![0x1a, 0x45, 0xdf, 0xa3];
        mkv.extend_from_slice(&[
            0x42, 0x82, 0x88, b'm', b'a', b't', b'r', b'o', b's', b'k', b'a',
        ]);
        mkv.extend(std::iter::repeat_n(0, 250));
        assert_eq!(text(&mkv, "clip.bin").mime, "video/x-matroska");

        assert_eq!(
            text(b"ID3\x04\x00\x00\x00\x00\x00\x00", "x.bin").kind,
            FileKind::Audio
        );
        assert_eq!(text(b"fLaC\x00\x00\x00\x22", "x.bin").mime, "audio/flac");
        let wav = b"RIFF\x24\x00\x00\x00WAVEfmt ";
        assert_eq!(text(wav, "x.txt").kind, FileKind::Audio);
        assert_eq!(text(&ogg(b"OpusHead"), "x.bin").mime, "audio/ogg");
        assert_eq!(text(&ogg(b"\x80theora"), "x.bin").kind, FileKind::Video);

        assert_eq!(text(b"wOFF\x00\x01\x00\x00", "f.ttf").mime, "font/woff");
        assert_eq!(text(b"wOF2\x00\x01\x00\x00", "f.bin").mime, "font/woff2");
        assert_eq!(text(b"OTTO\x00", "f.bin").mime, "font/otf");
        assert_eq!(text(b"ttcf\x00", "f.bin").mime, "font/collection");
        let ttf = b"\x00\x01\x00\x00\x00\x0a\x00\x80\x00\x03\x00\x20";
        assert_eq!(text(ttf, "f.otf").kind, FileKind::Font);
        // A font under a text name is still a font.
        assert_eq!(text(b"wOF2\x00\x01\x00\x00", "f.txt").kind, FileKind::Font);
    }

    #[test]
    fn archives_and_executables_get_a_truthful_mime() {
        let zip = b"PK\x03\x04\x14\x00\x00\x00\x08\x00";
        assert_eq!(text(zip, "bundle.zip").kind, FileKind::Archive);
        assert_eq!(text(zip, "report.docx").kind, FileKind::Binary);
        assert_eq!(
            text(zip, "report.docx").mime,
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
        );
        assert_eq!(text(zip, "book.epub").mime, "application/epub+zip");
        // Over the cap the same zip formats keep their verdict + MIME
        // from the name alone (one shared table, no divergence).
        for name in [
            "report.docx",
            "book.epub",
            "app.jar",
            "pkg.apk",
            "sheet.xlsx",
        ] {
            assert_eq!(
                classify_unreadable(Path::new(name)),
                text(zip, name),
                "{name}"
            );
        }
        assert_eq!(
            classify_unreadable(Path::new("bundle.zip")),
            text(zip, "bundle.zip")
        );
        // A tar's magic sits at offset 257, beyond an 8 KiB-less sniff.
        let mut tar = vec![0u8; 512];
        tar[257..262].copy_from_slice(b"ustar");
        assert_eq!(text(&tar, "x.tar").mime, "application/x-tar");
        assert_eq!(text(b"\x1f\x8b\x08\x00", "x.gz").kind, FileKind::Archive);
        assert_eq!(text(b"7z\xbc\xaf\x27\x1c", "x.7z").kind, FileKind::Archive);
        assert_eq!(text(b"\xfd7zXZ\x00", "x.dat").mime, "application/x-xz");
        assert_eq!(text(b"\x28\xb5\x2f\xfd", "x.zst").mime, "application/zstd");
        // A full (64-byte) ELF header; a truncated one is just bytes.
        let mut elf = b"\x7fELF\x02\x01\x01\x00".to_vec();
        elf.extend_from_slice(&[0; 56]);
        assert_eq!(text(&elf, "x").mime, "application/x-elf");
        assert_eq!(
            text(b"\x7fELF\x02\x01\x01\x00", "x").mime,
            "application/octet-stream"
        );
        assert_eq!(
            text(b"MZ\x90\x00", "x").mime,
            "application/vnd.microsoft.portable-executable"
        );
        // The literal word `true` is text, not a TrueType header.
        assert_eq!(text(b"true", "flag.json").kind, FileKind::Text);
        assert_eq!(
            text(b"SQLite format 3\0", "db.sqlite").mime,
            "application/vnd.sqlite3"
        );
    }

    #[test]
    fn kinds_round_trip_and_unknown_values_stay_extensible() {
        for k in [
            FileKind::Text,
            FileKind::Markdown,
            FileKind::Image,
            FileKind::Svg,
            FileKind::Pdf,
            FileKind::Audio,
            FileKind::Video,
            FileKind::Font,
            FileKind::Archive,
            FileKind::Symlink,
            FileKind::Binary,
            FileKind::Other,
        ] {
            let json = serde_json::to_string(&k).unwrap();
            assert_eq!(serde_json::from_str::<FileKind>(&json).unwrap(), k);
        }
        assert_eq!(serde_json::to_string(&FileKind::Pdf).unwrap(), "\"pdf\"");
        assert_eq!(
            serde_json::to_string(&FileKind::Symlink).unwrap(),
            "\"symlink\""
        );
        // A kind a newer peer sends must not break an older build.
        assert_eq!(
            serde_json::from_str::<FileKind>("\"hologram\"").unwrap(),
            FileKind::Other
        );
        assert_eq!(
            serde_json::from_str::<FileKind>("\"binary\"").unwrap(),
            FileKind::Binary
        );
    }

    #[test]
    fn read_head_stops_at_the_sniff_length() {
        let big = vec![7u8; SNIFF_LEN * 3];
        let mut cursor = big.as_slice();
        let head = read_head(&mut cursor).unwrap();
        assert_eq!(head.len(), SNIFF_LEN);
        let mut cursor = b"tiny".as_slice();
        let head = read_head(&mut cursor).unwrap();
        assert_eq!(head, b"tiny");
    }

    #[test]
    fn classify_file_reports_the_disk_verdict_and_size() {
        let dir = std::env::temp_dir().join(format!(
            "mygitui-filekind-{}-{}",
            std::process::id(),
            line!()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.md");
        std::fs::write(&path, b"# hi").unwrap();
        let (found, size) = classify_file(&path).unwrap();
        assert_eq!(found.kind, FileKind::Markdown);
        assert_eq!(size, 4);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_oversized_file_is_named_by_its_extension_only() {
        // The one over-cap rule for every lane: content that will never
        // ship whole must not be called editable text.
        let over = PREVIEW_MAX_BYTES + 1;
        let log = classify_sized(b"plain text\n", over, Path::new("server.log"));
        assert_eq!(log.kind, FileKind::Other);
        let png = classify_sized(b"\x89PNG\r\n\x1a\n", over, Path::new("big.png"));
        assert_eq!((png.kind, png.mime), (FileKind::Image, "image/png"));
        let small = classify_sized(b"plain text\n", 11, Path::new("server.log"));
        assert_eq!(small.kind, FileKind::Text);

        // On disk the same rule applies before any content is examined: a
        // sparse file of NUL bytes (binary if read) is named by its name.
        let dir = std::env::temp_dir().join(format!(
            "mygitui-filekind-{}-{}",
            std::process::id(),
            line!()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("server.log");
        std::fs::File::create(&path).unwrap().set_len(over).unwrap();
        let (found, size) = classify_file(&path).unwrap();
        assert_eq!(found.kind, FileKind::Other);
        assert_eq!(size, over);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
