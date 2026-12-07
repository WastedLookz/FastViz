//! Recognizing media files by extension.

use std::collections::HashSet;
use std::sync::Mutex;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Folder,
    Image,
    Video,
    /// Any other file: listed with its type's icon, not previewed.
    Other,
}

impl Kind {
    /// Every kind, in order (`kind as usize` indexes per-kind tables).
    pub const ALL: [Kind; 4] = [Self::Folder, Self::Image, Self::Video, Self::Other];

    pub fn is_media(self) -> bool {
        matches!(self, Self::Image | Self::Video)
    }
}

/// Whether `format` (a label from `classify`) is a camera RAW format.
pub fn is_raw(format: &str) -> bool {
    matches!(format, "CR2" | "ARW" | "NEF" | "CR3" | "DNG" | "RAW")
}

/// Facts about an image that need its contents, filled in lazily.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Meta {
    /// Pixel size as displayed (after EXIF/HEIF rotation).
    pub width: u32,
    pub height: u32,
    /// EXIF DateTimeOriginal as Unix time.
    pub taken: Option<i64>,
    /// Format detected from the content, which can differ from the extension.
    pub format: &'static str,
}

/// Every format label we produce, for mapping stored text back to `&'static str`.
const FORMATS: &[&str] = &[
    "JPEG", "PNG", "WebP", "GIF", "BMP", "TIFF", "CR2", "ARW", "NEF", "CR3", "DNG", "RAW", "HEIF",
    "AVIF", "JPEG XL", "MP4", "M4V", "MOV", "3GP", "3G2", "MKV", "WebM", "AVI", "WMV", "FLV",
    "MPEG", "MPEG-TS", "Ogg", "MXF", "DV",
];

pub fn format_label(name: &str) -> &'static str {
    FORMATS
        .iter()
        .copied()
        .find(|f| *f == name)
        .unwrap_or("Unknown")
}

/// The label for a non-media file: its extension in capitals ("PDF"), or "File".
/// Labels are interned up to a cap; there are normally only a few dozen distinct extensions.
pub fn other_label(name: &str) -> &'static str {
    const MAX_INTERNED: usize = 1024;
    static LABELS: Mutex<Option<HashSet<&'static str>>> = Mutex::new(None);
    let Some((stem, ext)) = name.rsplit_once('.') else {
        return "File";
    };
    if stem.is_empty()
        || !(1..=8).contains(&ext.len())
        || !ext.bytes().all(|b| b.is_ascii_alphanumeric())
        || ext.bytes().all(|b| b.is_ascii_digit())
    {
        return "File";
    }
    let mut upper = [0u8; 8];
    for (dst, &src) in upper.iter_mut().zip(ext.as_bytes()) {
        *dst = src.to_ascii_uppercase();
    }
    // SAFETY: every byte is ASCII alphanumeric.
    let key = std::str::from_utf8(&upper[..ext.len()]).expect("ASCII extension");
    let mut labels = LABELS.lock().unwrap_or_else(|e| e.into_inner());
    let labels = labels.get_or_insert_with(HashSet::new);
    if let Some(&label) = labels.get(key) {
        return label;
    }
    if labels.len() >= MAX_INTERNED {
        return "File";
    }
    let label: &'static str = Box::leak(key.to_owned().into_boxed_str());
    labels.insert(label);
    label
}

/// Classifies a file name by its extension, returning its kind and a short format label.
/// Content sniffing for files with missing or wrong extensions comes with the metadata pass.
pub fn classify(name: &str) -> Option<(Kind, &'static str)> {
    let (_, ext) = name.rsplit_once('.')?;
    if ext.len() > 4 || !ext.is_ascii() {
        return None;
    }
    let mut lower = [0u8; 4];
    for (dst, &src) in lower.iter_mut().zip(ext.as_bytes()) {
        *dst = src.to_ascii_lowercase();
    }
    use Kind::{Image, Video};
    Some(match &lower[..ext.len()] {
        b"jpg" | b"jpeg" | b"jpe" | b"jfif" => (Image, "JPEG"),
        b"png" => (Image, "PNG"),
        b"webp" => (Image, "WebP"),
        b"gif" => (Image, "GIF"),
        b"bmp" => (Image, "BMP"),
        b"tif" | b"tiff" => (Image, "TIFF"),
        b"heic" | b"heif" | b"hif" => (Image, "HEIF"),
        b"avif" => (Image, "AVIF"),
        b"jxl" => (Image, "JPEG XL"),
        b"cr2" => (Image, "CR2"),
        b"arw" | b"srf" | b"sr2" => (Image, "ARW"),
        b"nef" | b"nrw" => (Image, "NEF"),
        b"cr3" => (Image, "CR3"),
        b"dng" => (Image, "DNG"),
        // Fujifilm, Olympus, Panasonic, Pentax, Hasselblad, Phase One, Sigma,
        // Leica, and older Canon, Minolta, Kodak, Epson, Samsung.
        b"raf" | b"orf" | b"rw2" | b"pef" | b"3fr" | b"fff" | b"iiq" | b"x3f" | b"rwl" | b"crw"
        | b"mrw" | b"kdc" | b"dcr" | b"erf" | b"srw" => (Image, "RAW"),
        b"mp4" => (Video, "MP4"),
        b"m4v" => (Video, "M4V"),
        b"mov" | b"qt" => (Video, "MOV"),
        b"3gp" | b"3gpp" => (Video, "3GP"),
        b"3g2" => (Video, "3G2"),
        b"mkv" => (Video, "MKV"),
        b"webm" => (Video, "WebM"),
        b"avi" | b"divx" => (Video, "AVI"),
        b"wmv" | b"asf" => (Video, "WMV"),
        b"flv" | b"f4v" => (Video, "FLV"),
        b"mpg" | b"mpeg" | b"mpe" | b"m1v" | b"m2v" | b"vob" => (Video, "MPEG"),
        b"ts" | b"mts" | b"m2ts" | b"m2t" => (Video, "MPEG-TS"),
        b"ogv" => (Video, "Ogg"),
        b"mxf" => (Video, "MXF"),
        b"dv" => (Video, "DV"),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::{Kind, classify};

    #[test]
    fn classifies_common_names() {
        assert_eq!(classify("IMG_0001.JPG"), Some((Kind::Image, "JPEG")));
        assert_eq!(classify("clip.MOV"), Some((Kind::Video, "MOV")));
        assert_eq!(classify("a.b.m2ts"), Some((Kind::Video, "MPEG-TS")));
        assert_eq!(classify("notes.txt"), None);
        assert_eq!(classify("noextension"), None);
        assert_eq!(classify("weird.jpegxl"), None);
    }

    #[test]
    fn other_labels() {
        use super::other_label;
        assert_eq!(other_label("report.pdf"), "PDF");
        assert_eq!(other_label("archive.tar.gz"), "GZ");
        assert_eq!(other_label("README"), "File");
        assert_eq!(other_label(".bashrc"), "File");
        assert_eq!(other_label("archive.001"), "File");
        assert!(std::ptr::eq(other_label("a.zip"), other_label("b.ZIP")));
    }
}
