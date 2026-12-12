use std::{fs, io::Read, path::Path};

const LIMIT: u64 = 2 * 1024 * 1024;

pub(super) fn read(path: &Path) -> Option<Vec<u8>> {
    let extension = path.extension()?.to_str()?.to_ascii_lowercase();
    if !matches!(
        extension.as_str(),
        "txt" | "md" | "csv" | "json" | "log" | "png" | "jpg" | "jpeg" | "webp" | "gif"
    ) {
        return None;
    }
    let metadata = fs::symlink_metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() > LIMIT {
        return None;
    }
    let mut bytes = Vec::new();
    fs::File::open(path)
        .ok()?
        .take(LIMIT + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() as u64 <= LIMIT).then_some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_limits_types_and_size() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("note.TXT");
        fs::write(&path, "sample").unwrap();
        assert_eq!(read(&path).unwrap(), b"sample");
        fs::File::create(&path).unwrap().set_len(LIMIT + 1).unwrap();
        assert!(read(&path).is_none());
        let svg = dir.path().join("drawing.svg");
        fs::write(&svg, "<svg/>").unwrap();
        assert!(read(&svg).is_none());
    }
}
