use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

const PACKAGE_FORMAT: &str = "rdpmanager-connections";
const MANIFEST_NAME: &str = "connections.json";

/// One saved remote desktop connection.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Entry {
    pub id: String,
    pub name: String,
    pub host: String,
    pub username: String,
    #[serde(default)]
    pub password: String,
    /// File name of the .rdp file inside the app's data directory.
    pub file: String,
}

#[derive(Default, Serialize, Deserialize)]
struct Db {
    entries: Vec<Entry>,
}

pub struct Store {
    root: PathBuf,
    rdp_dir: PathBuf,
    pub entries: Vec<Entry>,
}

impl Store {
    pub fn load() -> Result<Self, String> {
        let root = dirs::data_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("rdpmanager");
        let rdp_dir = root.join("rdp");
        fs::create_dir_all(&rdp_dir)
            .map_err(|e| format!("无法创建数据目录 {}: {e}", rdp_dir.display()))?;

        let db_path = root.join("entries.json");
        let entries = match fs::read_to_string(&db_path) {
            Ok(text) => serde_json::from_str::<Db>(&text)
                .map(|db| db.entries)
                .map_err(|e| format!("读取 {} 失败: {e}", db_path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(format!("读取 {} 失败: {e}", db_path.display())),
        };

        Ok(Self {
            root,
            rdp_dir,
            entries,
        })
    }

    /// A store backed by the default location but with no loaded data, used when
    /// loading fails so the UI can still start and show the error.
    pub fn empty() -> Self {
        let root = dirs::data_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("rdpmanager");
        let rdp_dir = root.join("rdp");
        Self {
            root,
            rdp_dir,
            entries: Vec::new(),
        }
    }

    fn db_path(&self) -> PathBuf {
        self.root.join("entries.json")
    }

    pub fn save(&self) -> Result<(), String> {
        let text = serde_json::to_string_pretty(&Db {
            entries: self.entries.clone(),
        })
        .map_err(|e| format!("序列化失败: {e}"))?;
        fs::create_dir_all(&self.root).map_err(|e| format!("创建目录失败: {e}"))?;
        fs::write(self.db_path(), text).map_err(|e| format!("保存失败: {e}"))
    }

    pub fn rdp_path(&self, entry: &Entry) -> PathBuf {
        self.rdp_dir.join(&entry.file)
    }

    fn new_id(&self) -> String {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        format!("{nanos}-{}", self.entries.len())
    }

    fn unique_file(&self, stem: &str) -> String {
        let stem = sanitize(stem);
        let stem = if stem.is_empty() {
            "connection".to_string()
        } else {
            stem
        };
        let mut candidate = format!("{stem}.rdp");
        let mut n = 1;
        while self.rdp_dir.join(&candidate).exists()
            || self.entries.iter().any(|e| e.file == candidate)
        {
            candidate = format!("{stem}_{n}.rdp");
            n += 1;
        }
        candidate
    }

    /// Create a brand new connection by generating an .rdp file.
    pub fn create(
        &mut self,
        name: String,
        host: String,
        username: String,
        password: String,
    ) -> Result<Entry, String> {
        let name = name.trim().to_string();
        let host = host.trim().to_string();
        let username = username.trim().to_string();
        let password = password.trim().to_string();
        if host.is_empty() {
            return Err("地址不能为空".to_string());
        }

        let display_name = if name.is_empty() { host.clone() } else { name };
        let file = self.unique_file(&display_name);
        fs::create_dir_all(&self.rdp_dir).map_err(|e| format!("创建目录失败: {e}"))?;
        fs::write(self.rdp_dir.join(&file), build_rdp(&host, &username))
            .map_err(|e| format!("写入 .rdp 失败: {e}"))?;

        let entry = Entry {
            id: self.new_id(),
            name: display_name,
            host,
            username,
            password,
            file,
        };
        self.entries.push(entry.clone());
        self.save()?;
        Ok(entry)
    }

    /// Update an existing connection's fields and patch its .rdp file
    /// (preserving all original settings like gateway, proxy, etc.).
    pub fn update(
        &mut self,
        id: &str,
        name: String,
        host: String,
        username: String,
        password: String,
    ) -> Result<Entry, String> {
        let name = name.trim().to_string();
        let host = host.trim().to_string();
        let username = username.trim().to_string();
        let password = password.trim().to_string();
        if host.is_empty() {
            return Err("地址不能为空".to_string());
        }

        let Some(entry) = self.entries.iter_mut().find(|e| e.id == id) else {
            return Err("找不到该连接".to_string());
        };
        let display_name = if name.is_empty() { host.clone() } else { name };
        entry.name = display_name;
        entry.host = host.clone();
        entry.username = username.clone();
        entry.password = password;

        // Patch only the changed fields in the existing .rdp file so we
        // preserve gateway, proxy, authentication and other original settings.
        let rdp_path = self.rdp_dir.join(&entry.file);
        if rdp_path.exists() {
            let bytes = fs::read(&rdp_path)
                .map_err(|e| format!("读取 .rdp 失败: {e}"))?;
            let patched = patch_rdp(&bytes, &host, &username);
            fs::write(&rdp_path, patched)
                .map_err(|e| format!("写入 .rdp 失败: {e}"))?;
        } else {
            // File missing – fall back to generating a new one.
            fs::write(&rdp_path, build_rdp(&host, &username))
                .map_err(|e| format!("写入 .rdp 失败: {e}"))?;
        }

        let updated = entry.clone();
        self.save()?;
        Ok(updated)
    }

    /// Import an existing .rdp file from its raw bytes.
    pub fn import_bytes(&mut self, suggested_name: &str, bytes: &[u8]) -> Result<Entry, String> {
        if !suggested_name.to_ascii_lowercase().ends_with(".rdp") {
            return Err(format!("不是 .rdp 文件: {suggested_name}"));
        }

        let text = decode_rdp_text(bytes);
        let (host, username) = parse_rdp_meta(&text);
        let stem = Path::new(suggested_name)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("imported");
        let file = self.unique_file(stem);

        fs::create_dir_all(&self.rdp_dir).map_err(|e| format!("创建目录失败: {e}"))?;
        fs::write(self.rdp_dir.join(&file), bytes).map_err(|e| format!("保存 .rdp 失败: {e}"))?;

        let entry = Entry {
            id: self.new_id(),
            name: stem.to_string(),
            host,
            username,
            password: String::new(),
            file,
        };
        self.entries.push(entry.clone());
        self.save()?;
        Ok(entry)
    }

    /// Import either a single `.rdp` file or a `.zip` connection package.
    /// Returns `(added, updated)` for packages, or `(1, 0)` for a single `.rdp`.
    pub fn import_path(&mut self, src: &Path) -> Result<(usize, usize), String> {
        let ext = src
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let bytes = fs::read(src).map_err(|e| format!("读取 {} 失败: {e}", src.display()))?;
        match ext.as_str() {
            "rdp" => {
                let name = src
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("imported.rdp")
                    .to_string();
                self.import_bytes(&name, &bytes)?;
                Ok((1, 0))
            }
            "zip" => self.import_package(&bytes),
            _ => Err(format!("不是 .rdp 或连接包文件: {}", src.display())),
        }
    }

    /// Export connections as a `.zip` package containing each `.rdp` file plus
    /// `connections.json` with metadata (including saved passwords).
    /// When `ids` is empty all connections are exported.
    pub fn export_package(&self, ids: &[String]) -> Result<Vec<u8>, String> {
        let entries: Vec<&Entry> = if ids.is_empty() {
            self.entries.iter().collect()
        } else {
            self.entries
                .iter()
                .filter(|e| ids.iter().any(|id| id == &e.id))
                .collect()
        };
        if entries.is_empty() {
            return Err("没有可导出的连接".to_string());
        }

        let mut manifest = PackageManifest {
            format: PACKAGE_FORMAT.to_string(),
            version: 1,
            entries: Vec::with_capacity(entries.len()),
        };
        let buf = Cursor::new(Vec::new());
        let mut writer = ZipWriter::new(buf);
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

        for (index, entry) in entries.iter().enumerate() {
            let file = safe_zip_file(&entry.file)
                .unwrap_or_else(|_| format!("connection_{index}.rdp"));
            let bytes = fs::read(self.rdp_dir.join(&entry.file))
                .unwrap_or_else(|_| build_rdp(&entry.host, &entry.username).into_bytes());
            writer
                .start_file(&file, options)
                .map_err(|e| format!("写入连接包失败: {e}"))?;
            writer
                .write_all(&bytes)
                .map_err(|e| format!("写入连接包失败: {e}"))?;
            manifest.entries.push(PackageEntry {
                name: entry.name.clone(),
                host: entry.host.clone(),
                username: entry.username.clone(),
                password: entry.password.clone(),
                file,
            });
        }

        let json = serde_json::to_string_pretty(&manifest)
            .map_err(|e| format!("序列化连接包清单失败: {e}"))?;
        writer
            .start_file(MANIFEST_NAME, options)
            .map_err(|e| format!("写入连接包清单失败: {e}"))?;
        writer
            .write_all(json.as_bytes())
            .map_err(|e| format!("写入连接包清单失败: {e}"))?;
        let cursor = writer.finish().map_err(|e| format!("生成连接包失败: {e}"))?;
        Ok(cursor.into_inner())
    }

    /// Import a `.zip` connection package produced by `export_package`.
    /// Matching `(name, host, username)` entries are updated in place;
    /// others are added. Returns `(added, updated)`.
    pub fn import_package(&mut self, bytes: &[u8]) -> Result<(usize, usize), String> {
        let mut archive =
            ZipArchive::new(Cursor::new(bytes)).map_err(|e| format!("无法读取连接包: {e}"))?;
        let mut manifest_bytes = None;
        let mut files = HashMap::new();
        for i in 0..archive.len() {
            let mut file = archive
                .by_index(i)
                .map_err(|e| format!("读取连接包条目失败: {e}"))?;
            let name = file
                .name()
                .map_err(|e| format!("读取连接包文件名失败: {e}"))?
                .into_owned();
            if name == MANIFEST_NAME {
                let mut text = String::new();
                std::io::Read::read_to_string(&mut file, &mut text)
                    .map_err(|e| format!("读取连接包清单失败: {e}"))?;
                manifest_bytes = Some(text);
            } else if name.to_ascii_lowercase().ends_with(".rdp") {
                let mut data = Vec::new();
                std::io::Read::read_to_end(&mut file, &mut data)
                    .map_err(|e| format!("读取连接包文件失败: {e}"))?;
                files.insert(name, data);
            }
        }
        let manifest_text =
            manifest_bytes.ok_or_else(|| "连接包缺少 connections.json".to_string())?;
        let manifest: PackageManifest = serde_json::from_str(&manifest_text)
            .map_err(|e| format!("解析连接包清单失败: {e}"))?;
        if manifest.format != PACKAGE_FORMAT {
            return Err("不是 RDP Manager 连接包".to_string());
        }

        // Validate every entry before modifying the store.
        let mut prepared: Vec<(String, String, String, String, Vec<u8>)> =
            Vec::with_capacity(manifest.entries.len());
        for item in manifest.entries {
            let file = safe_zip_file(&item.file)?;
            let rdp_bytes = files.get(&file).cloned().unwrap_or_else(|| {
                build_rdp(&item.host, &item.username).into_bytes()
            });
            let (rdp_host, rdp_user) = parse_rdp_meta(&decode_rdp_text(&rdp_bytes));
            let host = if item.host.trim().is_empty() {
                rdp_host
            } else {
                item.host.trim().to_string()
            };
            let username = if item.username.trim().is_empty() {
                rdp_user
            } else {
                item.username.trim().to_string()
            };
            if host.is_empty() {
                return Err(format!("连接包中的「{}」缺少地址", item.name));
            }
            let name = if item.name.trim().is_empty() {
                host.clone()
            } else {
                item.name.trim().to_string()
            };
            prepared.push((name, host, username, item.password, rdp_bytes));
        }

        fs::create_dir_all(&self.rdp_dir).map_err(|e| format!("创建目录失败: {e}"))?;
        let mut added = 0;
        let mut updated = 0;
        for (name, host, username, password, rdp_bytes) in prepared {
            let key = (
                name.to_ascii_lowercase(),
                host.to_ascii_lowercase(),
                username.to_ascii_lowercase(),
            );
            if let Some(entry) = self.entries.iter_mut().find(|e| {
                (
                    e.name.to_ascii_lowercase(),
                    e.host.to_ascii_lowercase(),
                    e.username.to_ascii_lowercase(),
                ) == key
            }) {
                entry.password = password;
                fs::write(self.rdp_dir.join(&entry.file), rdp_bytes)
                    .map_err(|e| format!("写入 .rdp 失败: {e}"))?;
                updated += 1;
            } else {
                let file = self.unique_file(&name);
                fs::write(self.rdp_dir.join(&file), rdp_bytes)
                    .map_err(|e| format!("写入 .rdp 失败: {e}"))?;
                self.entries.push(Entry {
                    id: self.new_id(),
                    name,
                    host,
                    username,
                    password,
                    file,
                });
                added += 1;
            }
        }
        self.save()?;
        Ok((added, updated))
    }

    pub fn remove(&mut self, id: &str) -> Result<(), String> {
        let Some(pos) = self.entries.iter().position(|e| e.id == id) else {
            return Ok(());
        };
        let entry = self.entries.remove(pos);
        self.save()?;
        let path = self.rdp_dir.join(&entry.file);
        if path.exists() {
            let _ = fs::remove_file(path);
        }
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
struct PackageManifest {
    format: String,
    #[serde(default)]
    version: u32,
    entries: Vec<PackageEntry>,
}

#[derive(Serialize, Deserialize)]
struct PackageEntry {
    name: String,
    host: String,
    username: String,
    #[serde(default)]
    password: String,
    file: String,
}

/// Only flat `.rdp` file names are allowed inside a connection package.
fn safe_zip_file(name: &str) -> Result<String, String> {
    if name.is_empty()
        || name.contains(['/', '\\', '\0'])
        || name.contains("..")
        || !name.to_ascii_lowercase().ends_with(".rdp")
    {
        return Err(format!("连接包包含无效文件路径: {name}"));
    }
    Ok(name.to_string())
}

fn sanitize(s: &str) -> String {
    const BAD: [char; 9] = ['<', '>', ':', '"', '/', '\\', '|', '?', '*'];
    let cleaned: String = s
        .chars()
        .filter(|c| !c.is_control() && !BAD.contains(c))
        .take(64)
        .collect();
    cleaned.trim().trim_end_matches('.').trim().to_string()
}

fn build_rdp(host: &str, username: &str) -> String {
    let mut s = String::new();
    s.push_str("screen mode id:i:2\n");
    s.push_str("desktopwidth:i:1280\n");
    s.push_str("desktopheight:i:720\n");
    s.push_str("session bpp:i:32\n");
    s.push_str("compression:i:1\n");
    s.push_str("keyboardhook:i:2\n");
    s.push_str("displayconnectionbar:i:1\n");
    s.push_str("networkautodetect:i:1\n");
    s.push_str("bandwidthautodetect:i:1\n");
    s.push_str("allow font smoothing:i:1\n");
    s.push_str("allow desktop composition:i:1\n");
    s.push_str("disable full window drag:i:1\n");
    s.push_str("disable menu anims:i:1\n");
    s.push_str("bitmapcachepersistenable:i:1\n");
    s.push_str(&format!("full address:s:{host}\n"));
    if !username.is_empty() {
        s.push_str(&format!("username:s:{username}\n"));
    }
    s.push_str("audiomode:i:0\n");
    s.push_str("redirectprinters:i:1\n");
    s.push_str("redirectsmartcards:i:1\n");
    s.push_str("redirectclipboard:i:1\n");
    s.push_str("autoreconnection enabled:i:1\n");
    s.push_str("authentication level:i:2\n");
    s.push_str("prompt for credentials:i:0\n");
    s.push_str("negotiate security layer:i:1\n");
    s.push_str("remoteapplicationmode:i:0\n");
    s.push_str("alternate shell:s:\n");
    s.push_str("shell working directory:s:\n");
    s.push_str("gatewayhostname:s:\n");
    s.push_str("gatewayusagemethod:i:4\n");
    s.push_str("gatewaycredentialssource:i:4\n");
    s.push_str("gatewayprofileusagemethod:i:0\n");
    s.push_str("promptcredentialonce:i:0\n");
    s
}

/// Patch only the `full address` and `username` fields in an existing .rdp file,
/// preserving all other settings (gateway, authentication, proxy, etc.).
fn patch_rdp(existing_bytes: &[u8], host: &str, username: &str) -> String {
    let text = decode_rdp_text(existing_bytes);
    let mut lines: Vec<String> = text.lines().map(|l| l.to_string()).collect();
    let mut found_host = false;
    let mut found_user = false;

    for line in &mut lines {
        let key = line
            .split(':')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        match key.as_str() {
            "full address" => {
                *line = format!("full address:s:{host}");
                found_host = true;
            }
            "username" => {
                if username.is_empty() {
                    *line = String::new(); // will be filtered out below
                } else {
                    *line = format!("username:s:{username}");
                }
                found_user = true;
            }
            _ => {}
        }
    }

    // Remove blanked-out lines.
    lines.retain(|l| !l.is_empty());

    if !found_host {
        lines.push(format!("full address:s:{host}"));
    }
    if !found_user && !username.is_empty() {
        lines.push(format!("username:s:{username}"));
    }

    let mut result = lines.join("\n");
    if !result.ends_with('\n') {
        result.push('\n');
    }
    result
}

/// .rdp files are usually plain UTF-8, but mstsc sometimes writes UTF-16 with a BOM.
fn decode_rdp_text(bytes: &[u8]) -> String {
    if bytes.starts_with(&[0xFF, 0xFE]) {
        let units: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    if bytes.starts_with(&[0xFE, 0xFF]) {
        let units: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|c| u16::from_be_bytes([c[0], c[1]]))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    String::from_utf8_lossy(bytes).into_owned()
}

/// Pull the couple of fields we show in the list out of an .rdp file.
fn parse_rdp_meta(text: &str) -> (String, String) {
    let mut host = String::new();
    let mut username = String::new();
    for line in text.lines() {
        let mut parts = line.trim().splitn(3, ':');
        let key = parts.next().unwrap_or("").trim().to_ascii_lowercase();
        let _type = parts.next();
        let value = parts.next().unwrap_or("").trim();
        match key.as_str() {
            "full address" => host = value.to_string(),
            "username" => username = value.to_string(),
            _ => {}
        }
    }
    (host, username)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_store() -> (Store, PathBuf) {
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "rdpmanager-test-{}-{id}",
            std::process::id()
        ));
        let rdp_dir = root.join("rdp");
        fs::create_dir_all(&rdp_dir).unwrap();
        (
            Store {
                root: root.clone(),
                rdp_dir,
                entries: Vec::new(),
            },
            root,
        )
    }

    fn cleanup(root: &Path) {
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn export_import_round_trip_preserves_passwords_and_rdp_settings() {
        let (mut store, root) = temp_store();
        let e = store
            .create("生产服务器".into(), "10.0.0.1".into(), "admin".into(), "s3cr3t".into())
            .unwrap();
        // Add custom .rdp setting that must survive the round-trip.
        let rdp = store.rdp_path(&e);
        let mut text = fs::read_to_string(&rdp).unwrap();
        text.push_str("gatewayhostname:s:gateway.example.com\n");
        fs::write(&rdp, text).unwrap();

        let package = store.export_package(&[]).unwrap();
        let (mut restored, root2) = temp_store();
        let (added, updated) = restored.import_package(&package).unwrap();
        assert_eq!((added, updated), (1, 0));
        assert_eq!(restored.entries.len(), 1);
        let e2 = &restored.entries[0];
        assert_eq!(e2.name, "生产服务器");
        assert_eq!(e2.host, "10.0.0.1");
        assert_eq!(e2.username, "admin");
        assert_eq!(e2.password, "s3cr3t");
        let restored_rdp = fs::read_to_string(restored.rdp_path(e2)).unwrap();
        assert!(restored_rdp.contains("gatewayhostname:s:gateway.example.com"));
        assert!(restored_rdp.contains("full address:s:10.0.0.1"));

        cleanup(&root);
        cleanup(&root2);
    }

    #[test]
    fn reimport_updates_existing_entry_without_duplicates() {
        let (mut store, root) = temp_store();
        store
            .create("dev".into(), "192.168.1.10".into(), "user".into(), "old".into())
            .unwrap();
        let package = {
            let (mut src, root2) = temp_store();
            src.create("dev".into(), "192.168.1.10".into(), "user".into(), "new".into())
                .unwrap();
            let bytes = src.export_package(&[]).unwrap();
            cleanup(&root2);
            bytes
        };
        let (added, updated) = store.import_package(&package).unwrap();
        assert_eq!((added, updated), (0, 1));
        assert_eq!(store.entries.len(), 1);
        assert_eq!(store.entries[0].password, "new");
        cleanup(&root);
    }

    #[test]
    fn export_selected_ids_and_import_path_zip() {
        let (mut store, root) = temp_store();
        let a = store.create("a".into(), "10.0.0.1".into(), "".into(), "p1".into()).unwrap();
        store.create("b".into(), "10.0.0.2".into(), "".into(), "p2".into()).unwrap();
        let package = store.export_package(&[a.id.clone()]).unwrap();
        let zip_path = root.join("backup.zip");
        fs::write(&zip_path, &package).unwrap();

        let (mut restored, root2) = temp_store();
        assert_eq!(restored.import_path(&zip_path).unwrap(), (1, 0));
        assert_eq!(restored.entries.len(), 1);
        assert_eq!(restored.entries[0].name, "a");
        assert_eq!(restored.entries[0].password, "p1");

        cleanup(&root);
        cleanup(&root2);
    }

    #[test]
    fn rejects_non_package_zip_and_traversal_paths() {
        let (mut store, root) = temp_store();
        let buf = Cursor::new(Vec::new());
        let mut writer = ZipWriter::new(buf);
        writer
            .start_file("safe.rdp", SimpleFileOptions::default())
            .unwrap();
        writer.write_all(b"full address:s:1.2.3.4\n").unwrap();
        writer
            .start_file(MANIFEST_NAME, SimpleFileOptions::default())
            .unwrap();
        writer
            .write_all(
                br#"{"format":"rdpmanager-connections","version":1,"entries":[{"name":"evil","host":"1.2.3.4","username":"","password":"","file":"../outside.rdp"}]}"#,
            )
            .unwrap();
        let bytes = writer.finish().unwrap().into_inner();
        assert!(store.import_package(&bytes).is_err());

        let buf = Cursor::new(Vec::new());
        let mut writer = ZipWriter::new(buf);
        writer
            .start_file(MANIFEST_NAME, SimpleFileOptions::default())
            .unwrap();
        writer.write_all(br#"{"format":"other","entries":[]}"#).unwrap();
        let bytes = writer.finish().unwrap().into_inner();
        assert!(store.import_package(&bytes).is_err());
        assert!(store.entries.is_empty());
        cleanup(&root);
    }
}
