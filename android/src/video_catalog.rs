//! MediaStore order is newest first. Keep display order across filters and
//! selections, including when the same file is indexed more than once.
use std::collections::HashSet;
use std::path::PathBuf;

pub struct Video {
    pub id: i64,
    pub path: PathBuf,
    pub duration: i64,
    pub bytes: i64,
    key: String,
}

#[derive(Default)]
pub struct Catalog {
    pub items: Vec<Video>,
    pub visible: Vec<usize>,
    pub selected: HashSet<usize>,
    seen: HashSet<PathBuf>,
    filter: String,
}

impl Catalog {
    pub fn append(&mut self, page: &str) -> Result<(), serde_json::Error> {
        let rows: Vec<(i64, PathBuf, i64, i64)> = serde_json::from_str(page)?;
        for (id, path, duration, bytes) in rows {
            if bytes <= 0 || !path.is_absolute() || path.file_name().is_none() || !self.seen.insert(path.clone()) {
                continue;
            }
            let key = path.to_string_lossy().to_lowercase();
            if key.contains(&self.filter) { self.visible.push(self.items.len()); }
            self.items.push(Video { id, path, duration, bytes, key });
        }
        Ok(())
    }

    pub fn finish(&mut self) {
        self.seen = HashSet::new();
    }

    pub fn filter(&mut self, query: &str) {
        self.filter = query.trim().to_lowercase();
        self.visible = self.items.iter().enumerate()
            .filter_map(|(i, v)| v.key.contains(&self.filter).then_some(i)).collect();
    }

    pub fn toggle(&mut self, index: usize) {
        if !self.selected.remove(&index) { self.selected.insert(index); }
    }

    pub fn selection(&self) -> Vec<PathBuf> {
        self.items.iter().enumerate().filter(|(i, _)| self.selected.contains(i))
            .map(|(_, v)| v.path.clone()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const VIDEOS: &str = r#"[[71,"/Movies/Кино/Дубль 2.mp4",6500,500],[6,"/DCIM/Camera/a.mp4",0,1600]]"#;

    #[test]
    fn search_across_pages_ignores_case() {
        let mut c = Catalog::default();
        c.filter(" кино ");
        c.append(VIDEOS).unwrap();
        c.append(r#"[[72,"/SD/КИНО/1.mkv",10000,300]]"#).unwrap();
        assert_eq!(c.visible, [0,2]);
        c.filter("дУбЛЬ");
        assert_eq!(c.visible, [0]);
        c.filter("zzz");
        assert!(c.visible.is_empty());
        c.filter("");
        assert_eq!(c.visible, [0,1,2]);
    }

    #[test]
    fn select_across_folders_respects_media_order() {
        let mut c = Catalog::default();
        c.append(VIDEOS).unwrap();
        c.toggle(1);
        c.filter("кино");
        c.toggle(0);
        assert_eq!(c.selection(), [c.items[0].path.clone(), c.items[1].path.clone()]);
        c.toggle(0);
        assert_eq!(c.selection(), [c.items[1].path.clone()]);
    }

    #[test]
    fn rejects_duplicates_and_incomplete_entries() {
        let mut c = Catalog::default();
        c.append(VIDEOS).unwrap();
        c.append(VIDEOS).unwrap();
        c.append(r#"[[0,"",0,1],[1,"/pending.mp4",1,0],[2,"relative.mkv",1,2]]"#).unwrap();
        c.finish();
        assert_eq!(c.items.len(), 2);
        assert_eq!(c.items[0].duration, 6500);
        assert_eq!(c.items[1].bytes, 1600);
        assert_eq!(c.items[1].id, 6);
        assert!(c.append("bad").is_err());
    }
}
