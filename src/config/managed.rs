//! A folder of config files that the panel manages (TS: the list/read/edit/delete/move/upload
//! helpers of MacroHelper, AutoMacroHelper, RotateSceneHelper, ...). Paths are relative to the
//! folder and can never leave it. The operations here are plain file system work; callers
//! reload their data afterwards.
use anyhow::{bail, Result};
use serde_json::{json, Map, Value};
use std::{fs, path::{Path, PathBuf}};

/// What differs between the managed folders.
#[derive(Clone, Copy)]
pub struct Spec {
    /// Below the config root, e.g. `macros`.
    pub folder: &'static str,
    /// Used in error messages, e.g. `macro`.
    pub label: &'static str,
    /// Allowed file extensions, lower case, without the dot.
    pub extensions: &'static [&'static str],
}

pub struct Folder { root: PathBuf, spec: Spec }

/// TS `normalizeXPath`: `a/./b//c` -> `a/b/c`, `""`/`.` -> `""`; walking out of the folder is an error.
pub fn normalize_path(input: &str, label: &str) -> Result<String> {
    let mut parts: Vec<&str> = Vec::new();
    for part in input.split('/') {
        match part {
            "" | "." => {}
            ".." if parts.last().is_some_and(|last| *last != "..") => { parts.pop(); }
            other => parts.push(other),
        }
    }
    if parts.contains(&"..") { bail!("invalid {label} path"); }
    Ok(parts.join("/"))
}

/// TS `sanitizeXFileName`: runs of separators, then runs of unusual characters become `_`;
/// no leading dots; never empty.
pub fn sanitize_file_name(name: &str, fallback: &str) -> String {
    let collapse = |text: &str, replace: &dyn Fn(char) -> bool| {
        let mut result = String::new();
        let mut in_run = false;
        for ch in text.chars() {
            if replace(ch) {
                if !in_run { result.push('_'); }
                in_run = true;
            } else {
                result.push(ch);
                in_run = false;
            }
        }
        result
    };
    let separated = collapse(name.trim(), &|ch| ch == '/' || ch == '\\');
    let cleaned = collapse(&separated, &|ch| !(ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-')));
    let result = cleaned.trim_start_matches('.');
    if result.is_empty() { fallback.to_owned() } else { result.to_owned() }
}

/// Writes next to the target and renames over it, so readers never see half a file.
pub fn write_atomic(path: &Path, content: &str) -> Result<()> { write_atomic_bytes(path, content.as_bytes()) }

/// `write_atomic` for binary content.
pub fn write_atomic_bytes(path: &Path, content: &[u8]) -> Result<()> {
    let Some(directory) = path.parent() else { bail!("file has no folder") };
    fs::create_dir_all(directory)?;
    let temporary = directory.join(format!(".{}.tmp-{}", path.file_name().unwrap_or_default().to_string_lossy(), uuid::Uuid::new_v4().simple()));
    let result = (|| -> Result<()> {
        let mut file = fs::File::create(&temporary)?;
        std::io::Write::write_all(&mut file, content)?;
        file.sync_all()?;
        if let Ok(metadata) = fs::metadata(path) { fs::set_permissions(&temporary, metadata.permissions())?; }
        fs::rename(&temporary, path)?;
        Ok(())
    })();
    if result.is_err() { let _ = fs::remove_file(&temporary); }
    result
}

impl Folder {
    pub fn new(spec: Spec) -> Self { Self { root: super::file::config_root().join(spec.folder), spec } }

    #[cfg(test)]
    pub fn at(root: PathBuf, spec: Spec) -> Self { Self { root, spec } }

    pub fn root(&self) -> &Path { &self.root }
    pub fn normalize(&self, input: &str) -> Result<String> { normalize_path(input, self.spec.label) }

    /// Whether the extension (`.yaml`, any case) is one of the allowed ones.
    pub fn is_managed(&self, path: &Path) -> bool {
        path.extension().and_then(|extension| extension.to_str()).is_some_and(|extension| self.spec.extensions.contains(&extension.to_lowercase().as_str()))
    }

    pub fn is_json(path: &Path) -> bool {
        path.extension().and_then(|extension| extension.to_str()).is_some_and(|extension| extension.eq_ignore_ascii_case("json"))
    }

    /// TS `parseXConfigContent`: JSON by extension, YAML otherwise (empty YAML is `{}`).
    pub fn parse(path: &Path, content: &str) -> Result<Value> {
        if Self::is_json(path) { return Ok(serde_json::from_str(content)?); }
        Ok(match serde_saphyr::from_str::<Value>(content)? { Value::Null => json!({}), value => value })
    }

    /// The absolute path of `input`; creates the folder, as TS `resolveXPath` did.
    pub fn resolve(&self, input: &str) -> Result<PathBuf> {
        fs::create_dir_all(&self.root)?;
        Ok(self.root.join(self.normalize(input)?))
    }

    pub fn relative(&self, path: &Path) -> String { path.strip_prefix(&self.root).unwrap_or(path).to_string_lossy().replace('\\', "/") }

    /// Every managed file below `directory`, sorted.
    pub fn walk(&self, directory: &Path) -> Vec<PathBuf> {
        let Ok(entries) = fs::read_dir(directory) else { return Vec::new() };
        let mut files = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() { files.extend(self.walk(&path)); } else if path.is_file() && self.is_managed(&path) { files.push(path); }
        }
        files.sort();
        files
    }

    /// TS `resolveExistingXFile`: the path itself, then with an extension added, then by the name
    /// `name_in` reads from a file (or its file name).
    pub fn resolve_existing(&self, input: &str, name_in: impl Fn(&Path) -> Option<String>) -> Result<PathBuf> {
        let label = self.spec.label;
        if input.is_empty() { bail!("{label} path or name is required"); }
        let normalized = self.normalize(input)?;
        let direct = self.resolve(&normalized)?;
        if direct.exists() { return Ok(direct); }
        if Path::new(&normalized).extension().is_none() {
            for extension in self.spec.extensions {
                let path = self.resolve(&format!("{normalized}.{extension}"))?;
                if path.exists() { return Ok(path); }
            }
            for path in self.walk(&self.root) {
                let stem = path.file_stem().map(|stem| stem.to_string_lossy().into_owned());
                if stem.as_deref() == Some(normalized.as_str()) || name_in(&path).as_deref() == Some(normalized.as_str()) { return Ok(path); }
            }
        }
        bail!("{label} file not found")
    }

    /// TS `resolveEditableXFile`: an existing file, or where a new one would go.
    pub fn resolve_editable(&self, input: &str, name_in: impl Fn(&Path) -> Option<String>) -> Result<PathBuf> {
        if input.is_empty() { bail!("{} path or name is required", self.spec.label); }
        if let Ok(path) = self.resolve_existing(input, name_in) { return Ok(path); }
        let normalized = self.normalize(input)?;
        if Path::new(&normalized).extension().is_none() {
            return self.resolve(&format!("{}.{}", sanitize_file_name(&normalized, self.spec.label), self.spec.extensions[0]));
        }
        self.resolve(&normalized)
    }

    /// Folders first, then files by name; `{name, path, type, extension?}`.
    pub fn list(&self, input: &str) -> Result<Vec<Value>> {
        let directory = self.resolve(input)?;
        if !directory.exists() { return Ok(Vec::new()); }
        if !directory.is_dir() { bail!("{} path is not a directory", self.spec.label); }
        let base = self.normalize(input)?;
        let mut entries: Vec<(bool, String)> = Vec::new();
        for entry in fs::read_dir(&directory)?.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if path.is_dir() { entries.push((true, name)); } else if path.is_file() && self.is_managed(&path) { entries.push((false, name)); }
        }
        // `localeCompare`: case-insensitive first, lowercase before uppercase on ties
        entries.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.to_lowercase().cmp(&b.1.to_lowercase()).then_with(|| b.1.cmp(&a.1))));
        Ok(entries.into_iter().map(|(directory, name)| {
            let mut entry = Map::new();
            entry.insert("name".into(), json!(name));
            entry.insert("path".into(), json!(if base.is_empty() { name.clone() } else { format!("{base}/{name}") }));
            entry.insert("type".into(), json!(if directory { "directory" } else { "file" }));
            if let (false, Some(extension)) = (directory, Path::new(&name).extension()) { entry.insert("extension".into(), json!(extension.to_string_lossy())); }
            Value::Object(entry)
        }).collect())
    }

    /// `{path, content}` of a managed file.
    pub fn read(&self, input: &str, name_in: impl Fn(&Path) -> Option<String>) -> Result<Value> {
        let path = self.resolve_existing(input, name_in)?;
        if !path.is_file() { bail!("{} file not found", self.spec.label); }
        if !self.is_managed(&path) { bail!("unsupported {} file type", self.spec.label); }
        Ok(json!({"path": self.relative(&path), "content": fs::read_to_string(&path)?}))
    }

    /// Validates and writes `content` to the file `input` names (new files are created).
    /// Empty content is refused. Returns the file.
    pub fn edit(&self, input: &str, content: &str, name_in: impl Fn(&Path) -> Option<String>) -> Result<PathBuf> {
        let path = self.resolve_editable(input, name_in)?;
        if !self.is_managed(&path) { bail!("{} file must be {}", self.spec.label, self.extension_list()); }
        if content.trim().is_empty() { bail!("refusing to write empty {}", self.spec.label); }
        Self::parse(&path, content)?;
        write_atomic(&path, content)?;
        Ok(path)
    }

    fn extension_list(&self) -> String {
        let dotted: Vec<String> = self.spec.extensions.iter().map(|extension| format!(".{extension}")).collect();
        match dotted.split_last() { Some((last, rest)) if !rest.is_empty() => format!("{} or {last}", rest.join(", ")), _ => dotted.join("") }
    }

    /// Moves a file or folder; neither end may escape the folder, the target must not exist.
    pub fn rename(&self, source: &str, target: &str) -> Result<(PathBuf, PathBuf)> {
        let (from, to) = (self.resolve(source)?, self.resolve(target)?);
        if !from.exists() { bail!("source {} path not found", self.spec.label); }
        if to.exists() { bail!("target {} path already exists", self.spec.label); }
        if let Some(parent) = to.parent() { fs::create_dir_all(parent)?; }
        fs::rename(&from, &to)?;
        Ok((from, to))
    }

    /// `{path}` of a new folder `name` below `input`.
    pub fn create_folder(&self, input: &str, name: &str) -> Result<Value> {
        if name.is_empty() { bail!("folder name is required"); }
        let joined = format!("{input}/{name}");
        fs::create_dir_all(self.resolve(&joined)?)?;
        Ok(json!({"path": self.normalize(&joined)?}))
    }

    /// The file name an upload gets: sanitized stem, lower-case extension (default first one).
    pub fn upload_name(&self, original: &str) -> Result<(String, String)> {
        let path = Path::new(original);
        let extension = path.extension().map_or_else(|| self.spec.extensions[0].to_owned(), |extension| extension.to_string_lossy().to_lowercase());
        let stem = path.file_stem().map(|stem| stem.to_string_lossy().into_owned()).unwrap_or_default();
        if !self.spec.extensions.contains(&extension.as_str()) { bail!("unsupported {} file type: {original}", self.spec.label); }
        Ok((format!("{}.{extension}", sanitize_file_name(&stem, self.spec.label)), extension))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPEC: Spec = Spec { folder: "things", label: "thing", extensions: &["yaml", "yml", "json"] };

    fn temp() -> Folder {
        let path = std::env::temp_dir().join(format!("streambot-managed-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&path).unwrap();
        Folder::at(path, SPEC)
    }

    fn name_in(path: &Path) -> Option<String> {
        Folder::parse(path, &fs::read_to_string(path).ok()?).ok()?.get("name")?.as_str().map(str::to_owned)
    }

    #[test]
    fn paths_normalize_and_cannot_escape() {
        assert_eq!(normalize_path("a/./b//c", "thing").unwrap(), "a/b/c");
        assert_eq!(normalize_path("/a/b/", "thing").unwrap(), "a/b");
        assert_eq!(normalize_path(".", "thing").unwrap(), "");
        assert_eq!(normalize_path("a/../b", "thing").unwrap(), "b");
        assert_eq!(normalize_path("../x", "thing").unwrap_err().to_string(), "invalid thing path");
        assert!(normalize_path("a/../../x", "thing").is_err());
    }

    #[test]
    fn file_names_are_sanitized() {
        assert_eq!(sanitize_file_name(" my thing!! ", "thing"), "my_thing_");
        assert_eq!(sanitize_file_name("a/b\\c", "thing"), "a_b_c");
        assert_eq!(sanitize_file_name("a/!b", "thing"), "a__b");
        assert_eq!(sanitize_file_name("..hidden", "thing"), "hidden");
        assert_eq!(sanitize_file_name("äö.x", "thing"), "_.x");
        assert_eq!(sanitize_file_name("...", "thing"), "thing");
    }

    #[test]
    fn listing_puts_folders_first_and_hides_other_files() {
        let folder = temp();
        fs::create_dir_all(folder.root.join("zeta")).unwrap();
        fs::create_dir_all(folder.root.join("sub")).unwrap();
        for name in ["b.yaml", "A.yml", "c.json", "notes.txt"] { fs::write(folder.root.join(name), "x").unwrap(); }
        fs::write(folder.root.join("sub/in.yaml"), "x").unwrap();
        let top = folder.list("").unwrap();
        assert_eq!(top.iter().map(|entry| entry["name"].as_str().unwrap()).collect::<Vec<_>>(), ["sub", "zeta", "A.yml", "b.yaml", "c.json"]);
        assert_eq!(top[2], json!({"name": "A.yml", "path": "A.yml", "type": "file", "extension": "yml"}));
        assert_eq!(top[0].to_string(), r#"{"name":"sub","path":"sub","type":"directory"}"#);
        assert_eq!(folder.list("sub").unwrap()[0]["path"], "sub/in.yaml");
        assert!(folder.list("missing").unwrap().is_empty());
        assert_eq!(folder.list("b.yaml").unwrap_err().to_string(), "thing path is not a directory");
        fs::remove_dir_all(&folder.root).unwrap();
    }

    #[test]
    fn files_resolve_by_path_extension_or_name() {
        let folder = temp();
        fs::create_dir_all(folder.root.join("group")).unwrap();
        fs::write(folder.root.join("one.yaml"), "name: one\n").unwrap();
        fs::write(folder.root.join("group/file_name.yml"), "name: renamed\n").unwrap();
        let relative = |input: &str| folder.resolve_existing(input, name_in).map(|path| folder.relative(&path));
        assert_eq!(relative("one.yaml").unwrap(), "one.yaml");
        assert_eq!(relative("one").unwrap(), "one.yaml");
        assert_eq!(relative("renamed").unwrap(), "group/file_name.yml");
        assert_eq!(relative("file_name").unwrap(), "group/file_name.yml");
        assert_eq!(relative("nope").unwrap_err().to_string(), "thing file not found");
        assert_eq!(relative("").unwrap_err().to_string(), "thing path or name is required");
        assert_eq!(folder.relative(&folder.resolve_editable("brand new!", name_in).unwrap()), "brand_new_.yaml");
        assert_eq!(folder.relative(&folder.resolve_editable("x/new.json", name_in).unwrap()), "x/new.json");
        assert_eq!(folder.read("one", name_in).unwrap(), json!({"path": "one.yaml", "content": "name: one\n"}));
        fs::write(folder.root.join("group/readme.txt"), "x").unwrap();
        assert_eq!(folder.read("group/readme.txt", name_in).unwrap_err().to_string(), "unsupported thing file type");
        fs::remove_dir_all(&folder.root).unwrap();
    }

    #[test]
    fn editing_validates_and_keeps_the_text_as_written() {
        let folder = temp();
        let content = "# comment\nname:   spaced\ntasks: []\n";
        let path = folder.edit("new one", content, name_in).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), content);
        assert_eq!(folder.relative(&path), "new_one.yaml");
        assert_eq!(folder.edit("new_one", " \n", name_in).unwrap_err().to_string(), "refusing to write empty thing");
        assert!(folder.edit("bad.json", "name: x", name_in).is_err());
        assert_eq!(folder.edit("x.txt", "a: 1", name_in).unwrap_err().to_string(), "thing file must be .yaml, .yml or .json");
        assert!(!folder.root.join("bad.json").exists());
        fs::remove_dir_all(&folder.root).unwrap();
    }

    #[test]
    fn moving_and_folders() {
        let folder = temp();
        fs::write(folder.root.join("a.yaml"), "x: 1").unwrap();
        fs::write(folder.root.join("b.yaml"), "x: 2").unwrap();
        assert_eq!(folder.rename("a.yaml", "b.yaml").unwrap_err().to_string(), "target thing path already exists");
        assert_eq!(folder.rename("nope", "c").unwrap_err().to_string(), "source thing path not found");
        folder.rename("a.yaml", "deep/er/a.yaml").unwrap();
        assert!(folder.root.join("deep/er/a.yaml").is_file());
        assert!(folder.rename("a.yaml", "../out.yaml").is_err());
        assert_eq!(folder.create_folder("deep", "new").unwrap(), json!({"path": "deep/new"}));
        assert!(folder.root.join("deep/new").is_dir());
        assert_eq!(folder.create_folder("", "").unwrap_err().to_string(), "folder name is required");
        fs::remove_dir_all(&folder.root).unwrap();
    }

    #[test]
    fn upload_names() {
        let folder = temp();
        assert_eq!(folder.upload_name("My Macro!.YAML").unwrap(), ("My_Macro_.yaml".to_owned(), "yaml".to_owned()));
        assert_eq!(folder.upload_name("plain").unwrap().0, "plain.yaml");
        assert_eq!(folder.upload_name("x.exe").unwrap_err().to_string(), "unsupported thing file type: x.exe");
        fs::remove_dir_all(&folder.root).unwrap();
    }
}
