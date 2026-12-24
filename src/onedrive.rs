//! 個人用 OneDrive への Graph アップロード。トークン・署名付きURLはログに出さない。
use std::fs::{File, OpenOptions};
use std::io::Read;
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use reqwest::blocking::{Client, RequestBuilder, Response};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

const AUTH: &str = "https://login.microsoftonline.com/consumers/oauth2/v2.0";
const GRAPH: &str = "https://graph.microsoft.com/v1.0";
const SCOPE: &str = "https://graph.microsoft.com/Files.ReadWrite offline_access";
const CHUNK: usize = 320 * 1024 * 16;
const DEFAULT_CLIENT_ID: &str = "dd948c72-058f-4c56-83d2-5b4a71babf30";

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub enabled: bool,
    #[serde(deserialize_with = "deserialize_client_id")]
    pub client_id: String,
    pub remote_folder: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: false,
            client_id: DEFAULT_CLIENT_ID.into(),
            remote_folder: "AutoBackup".into(),
        }
    }
}

/// 旧設定で保存された空欄にも既定値を適用し、明示された別IDは維持する。
fn deserialize_client_id<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<String, D::Error> {
    let value = String::deserialize(deserializer)?;
    Ok(if value.trim().is_empty() {
        DEFAULT_CLIENT_ID.into()
    } else {
        value
    })
}

impl Settings {
    pub fn validate(&self) -> Result<(), String> {
        let id = self.client_id.as_bytes();
        if id.len() != 36
            || !id.iter().enumerate().all(|(i, b)| {
                if [8, 13, 18, 23].contains(&i) {
                    *b == b'-'
                } else {
                    b.is_ascii_hexdigit()
                }
            })
        {
            return Err("OneDriveのクライアントIDはアプリ登録のGUIDを指定してください。".into());
        }
        remote_parts(&self.remote_folder)?;
        Ok(())
    }
}

fn remote_parts(path: &str) -> Result<Vec<&str>, String> {
    let parts: Vec<_> = path.split('/').collect();
    if parts.iter().any(|p| {
        p.is_empty()
            || *p == "."
            || *p == ".."
            || p.ends_with([' ', '.'])
            || p.starts_with(' ')
            || p.chars()
                .any(|c| c.is_control() || "\\:*?\"<>|".contains(c))
    }) {
        return Err(
            "OneDrive保存先・ファイル名が不正です。空要素・相対移動・禁止文字は使用できません。"
                .into(),
        );
    }
    Ok(parts)
}

fn encode(value: &str) -> String {
    value
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

fn client() -> Result<Client, String> {
    Client::builder()
        .timeout(Duration::from_secs(120))
        .connect_timeout(Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| "OneDrive通信を初期化できません。".into())
}

fn transport(_: reqwest::Error) -> String {
    "OneDriveとの通信に失敗しました。次回実行時に再送信します。".into()
}

fn response_json(response: Response) -> Result<Value, String> {
    let status = response.status();
    if !status.is_success() {
        return Err(format!(
            "OneDrive要求が失敗しました (HTTP {})。認証・権限・容量を確認してください。",
            status.as_u16()
        ));
    }
    response
        .json()
        .map_err(|_| "OneDriveの応答を解析できません。".into())
}

fn field<'a>(v: &'a Value, key: &str) -> Result<&'a str, String> {
    v[key]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("OneDrive応答に {key} がありません。"))
}

fn token_path(settings: &Settings) -> Result<PathBuf, String> {
    let local = std::env::var_os("LOCALAPPDATA").ok_or("LOCALAPPDATA がありません。")?;
    settings.validate()?;
    Ok(PathBuf::from(local)
        .join("AutoBackup")
        .join("OneDrive")
        .join(format!("{}.bin", settings.client_id.to_lowercase())))
}

#[repr(C)]
struct Blob {
    len: u32,
    data: *mut u8,
}
#[link(name = "crypt32")]
extern "system" {
    fn CryptProtectData(
        input: *const Blob,
        description: *const u16,
        entropy: *const Blob,
        reserved: *mut std::ffi::c_void,
        prompt: *mut std::ffi::c_void,
        flags: u32,
        output: *mut Blob,
    ) -> i32;
    fn CryptUnprotectData(
        input: *const Blob,
        description: *mut *mut u16,
        entropy: *const Blob,
        reserved: *mut std::ffi::c_void,
        prompt: *mut std::ffi::c_void,
        flags: u32,
        output: *mut Blob,
    ) -> i32;
}
#[link(name = "kernel32")]
extern "system" {
    fn LocalFree(memory: *mut std::ffi::c_void) -> *mut std::ffi::c_void;
}

fn protect(data: &[u8], encrypt: bool) -> Result<Vec<u8>, String> {
    let input = Blob {
        len: data
            .len()
            .try_into()
            .map_err(|_| "認証情報が大きすぎます。")?,
        data: data.as_ptr() as *mut u8,
    };
    let mut output = Blob {
        len: 0,
        data: std::ptr::null_mut(),
    };
    let null = std::ptr::null_mut();
    let ok = unsafe {
        if encrypt {
            CryptProtectData(
                &input,
                std::ptr::null(),
                std::ptr::null(),
                null,
                null,
                1,
                &mut output,
            )
        } else {
            CryptUnprotectData(
                &input,
                std::ptr::null_mut(),
                std::ptr::null(),
                null,
                null,
                1,
                &mut output,
            )
        }
    };
    if ok == 0 {
        return Err(
            "OneDrive認証情報を保護・復号できません。同じWindowsユーザーで再接続してください。"
                .into(),
        );
    }
    let result = unsafe { std::slice::from_raw_parts(output.data, output.len as usize).to_vec() };
    unsafe {
        LocalFree(output.data.cast());
    }
    Ok(result)
}

fn save_refresh(settings: &Settings, token: &str) -> Result<(), String> {
    let path = token_path(settings)?;
    let bytes = protect(token.as_bytes(), true)?;
    std::fs::create_dir_all(path.parent().unwrap())
        .map_err(|_| "認証情報の保存先を作成できません。")?;
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, bytes).map_err(|_| "認証情報を保存できません。")?;
    crate::winfs::replace_atomically(&tmp, &path).map_err(|_| "認証情報を更新できません。".into())
}

pub fn login(settings: &Settings, show: impl Fn(&str)) -> Result<(), String> {
    login_cancellable(settings, &AtomicBool::new(false), show)
}

pub fn login_cancellable(
    settings: &Settings,
    cancel: &AtomicBool,
    show: impl Fn(&str),
) -> Result<(), String> {
    settings.validate()?;
    let _lock = credential_lock(settings)?;
    let http = client()?;
    let device = response_json(
        http.post(format!("{AUTH}/devicecode"))
            .form(&[("client_id", settings.client_id.as_str()), ("scope", SCOPE)])
            .send()
            .map_err(transport)?,
    )?;
    show(&format!(
        "{} を開き、コード {} を入力して個人用Microsoftアカウントでサインインしてください。",
        field(&device, "verification_uri")?,
        field(&device, "user_code")?
    ));
    let code = field(&device, "device_code")?;
    let deadline = Instant::now()
        + Duration::from_secs(device["expires_in"].as_u64().unwrap_or(900).min(1800));
    let mut interval = device["interval"].as_u64().unwrap_or(5).clamp(1, 60);
    while Instant::now() < deadline {
        wait(cancel, interval)?;
        let response = http
            .post(format!("{AUTH}/token"))
            .form(&[
                ("client_id", settings.client_id.as_str()),
                ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                ("device_code", code),
            ])
            .send()
            .map_err(transport)?;
        if response.status().is_success() {
            let token = response_json(response)?;
            personal_drive(&http, field(&token, "access_token")?, GRAPH)?;
            check_cancel(cancel)?;
            return save_refresh(settings, field(&token, "refresh_token")?);
        }
        let error: Value = response.json().map_err(transport)?;
        match error["error"].as_str() {
            Some("authorization_pending") => {}
            Some("slow_down") => interval = (interval + 5).min(60),
            _ => {
                return Err(
                    "OneDriveへの接続が拒否されたか期限切れです。再度接続してください。".into(),
                )
            }
        }
    }
    Err("OneDrive接続の有効期限が切れました。".into())
}

fn personal_drive(http: &Client, token: &str, graph: &str) -> Result<(), String> {
    let drive = response_json(
        http.get(format!("{graph}/me/drive"))
            .bearer_auth(token)
            .send()
            .map_err(transport)?,
    )?;
    if drive["driveType"] != "personal" {
        return Err("個人用OneDriveのみ利用できます。".into());
    }
    Ok(())
}

struct Uploader<'a> {
    http: Client,
    settings: &'a Settings,
    token: String,
    cancel: &'a AtomicBool,
    graph: String,
}

fn check_cancel(cancel: &AtomicBool) -> Result<(), String> {
    if cancel.load(Ordering::Relaxed) {
        Err("OneDriveアップロードを中断しました。".into())
    } else {
        Ok(())
    }
}

fn wait(cancel: &AtomicBool, seconds: u64) -> Result<(), String> {
    for _ in 0..seconds * 10 {
        check_cancel(cancel)?;
        std::thread::sleep(Duration::from_millis(100));
    }
    Ok(())
}

impl Uploader<'_> {
    fn refresh(&mut self) -> Result<(), String> {
        let bytes = std::fs::read(token_path(self.settings)?).map_err(|_| {
            "OneDrive未接続です。--onedrive-login --target <名前> で接続してください。"
        })?;
        let refresh =
            String::from_utf8(protect(&bytes, false)?).map_err(|_| "認証情報が破損しています。")?;
        let token = response_json(
            self.http
                .post(format!("{AUTH}/token"))
                .form(&[
                    ("client_id", self.settings.client_id.as_str()),
                    ("grant_type", "refresh_token"),
                    ("refresh_token", refresh.as_str()),
                    ("scope", SCOPE),
                ])
                .send()
                .map_err(transport)?,
        )?;
        self.token = field(&token, "access_token")?.to_string();
        if let Some(value) = token["refresh_token"].as_str() {
            save_refresh(self.settings, value)?;
        }
        Ok(())
    }

    // 署名付きuploadUrlにはBearerを付けない。401の再認証はGraph要求だけ。
    fn request(
        &mut self,
        authorized: bool,
        build: impl Fn(&Client) -> RequestBuilder,
    ) -> Result<Response, String> {
        for attempt in 0..4 {
            check_cancel(self.cancel)?;
            let request = build(&self.http);
            let response = if authorized {
                request.bearer_auth(&self.token)
            } else {
                request
            }
            .send()
            .map_err(transport)?;
            if authorized && response.status().as_u16() == 401 && attempt == 0 {
                self.refresh()?;
                continue;
            }
            if matches!(response.status().as_u16(), 429 | 500 | 502 | 503 | 504) && attempt < 3 {
                let delay = response
                    .headers()
                    .get("Retry-After")
                    .and_then(|s| s.to_str().ok())
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or(2u64.pow(attempt));
                // 長い待機要求を切り詰めて早期再送しない。次回実行に持ち越す。
                if delay > 60 {
                    return Err("OneDriveが待機を要求しました。次回実行時に再送信します。".into());
                }
                wait(self.cancel, delay)?;
                continue;
            }
            return Ok(response);
        }
        Err("OneDriveの再試行回数を超えました。".into())
    }

    fn folder(&mut self, parent: &str, name: &str) -> Result<String, String> {
        remote_parts(name)?;
        let url = format!(
            "{}/me/drive/items/{}:/{}",
            self.graph,
            encode(parent),
            encode(name)
        );
        let response = self.request(true, |h| h.get(&url))?;
        let item = if response.status().as_u16() == 404 {
            let url = format!("{}/me/drive/items/{}/children", self.graph, encode(parent));
            let body =
                json!({"name": name, "folder": {}, "@microsoft.graph.conflictBehavior": "fail"});
            let created = self.request(true, |h| h.post(&url).json(&body))?;
            if created.status().as_u16() == 409 {
                let url = format!(
                    "{}/me/drive/items/{}:/{}",
                    self.graph,
                    encode(parent),
                    encode(name)
                );
                response_json(self.request(true, |h| h.get(&url))?)?
            } else {
                response_json(created)?
            }
        } else {
            response_json(response)?
        };
        if !item["folder"].is_object() {
            return Err("OneDrive保存先に同名ファイルがあります。".into());
        }
        Ok(field(&item, "id")?.to_string())
    }

    fn file(&mut self, parent: &str, path: &Path) -> Result<(), String> {
        check_cancel(self.cancel)?;
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or("ファイル名を変換できません。")?;
        remote_parts(name)?;
        // 書込みと削除を拒否して、送信中に成果物が差し替わることを防ぐ。
        let mut file = OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(path)
            .map_err(|e| format!("アップロード元を開けません ({}): {e}", path.display()))?;
        let size = file.metadata().map_err(|e| e.to_string())?.len();
        let url = format!(
            "{}/me/drive/items/{}:/{}:",
            self.graph,
            encode(parent),
            encode(name)
        );
        if size == 0 {
            let item = response_json(self.request(true, |h| {
                h.put(format!("{url}/content"))
                    .header("Content-Type", "application/octet-stream")
                    .body(Vec::new())
            })?)?;
            return verify_size(&item, size);
        }
        let session = response_json(self.request(true, |h| {
            h.post(format!("{url}/createUploadSession")).json(
                &json!({"item": {"@microsoft.graph.conflictBehavior": "replace", "name": name}}),
            )
        })?)?;
        let upload_url = field(&session, "uploadUrl")?.to_string();
        if !upload_url.starts_with("https://") {
            return Err("OneDriveのアップロードURLがHTTPSではありません。".into());
        }
        let result = self.chunks(&upload_url, &mut file, size);
        if result.is_err() {
            // エラー後のセッション取消はベストエフォート。ローカル成果物は保持する。
            let _ = self
                .http
                .delete(&upload_url)
                .timeout(Duration::from_secs(10))
                .send();
        }
        result
    }

    fn chunks(&mut self, url: &str, file: &mut File, size: u64) -> Result<(), String> {
        let mut offset = 0;
        while offset < size {
            let len = (size - offset).min(CHUNK as u64) as usize;
            let mut bytes = vec![0; len];
            file.read_exact(&mut bytes)
                .map_err(|_| "アップロード元の読み取りに失敗しました。")?;
            let end = offset + len as u64;
            let response = self.request(false, |h| {
                h.put(url)
                    .header("Content-Length", len)
                    .header(
                        "Content-Range",
                        format!("bytes {}-{}/{}", offset, end - 1, size),
                    )
                    .body(bytes.clone())
            })?;
            let status = response.status().as_u16();
            let item = response_json(response)?;
            if end == size {
                if status != 200 && status != 201 {
                    return Err("OneDriveのアップロード完了を確認できません。".into());
                }
                return verify_size(&item, size);
            }
            if status != 202
                || item["nextExpectedRanges"].as_array().is_none_or(|ranges| {
                    ranges.len() != 1 || ranges[0].as_str() != Some(&format!("{end}-"))
                })
            {
                return Err("OneDriveの受信位置が一致しません。次回実行時に再送信します。".into());
            }
            offset = end;
        }
        Err("OneDriveアップロードが完了しませんでした。".into())
    }

    fn artifact(&mut self, parent: &str, path: &Path) -> Result<(), String> {
        check_cancel(self.cancel)?;
        let md =
            std::fs::symlink_metadata(path).map_err(|e| format!("成果物を読み取れません: {e}"))?;
        use std::os::windows::fs::MetadataExt;
        if md.file_attributes() & 0x400 != 0 {
            return Err("OneDrive送信元にリンクまたは再解析ポイントがあります。".into());
        }
        if md.is_file() {
            return self.file(parent, path);
        }
        if !md.is_dir() {
            return Err("OneDrive送信元は通常ファイル・フォルダに限ります。".into());
        }
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or("フォルダ名を変換できません。")?;
        let id = self.folder(parent, name)?;
        for entry in std::fs::read_dir(path).map_err(|e| e.to_string())? {
            let entry = entry.map_err(|e| e.to_string())?;
            if entry
                .file_name()
                .to_string_lossy()
                .ends_with(crate::winfs::TEMP_SUFFIX)
            {
                continue;
            }
            self.artifact(&id, &entry.path())?;
        }
        Ok(())
    }
}

fn verify_size(item: &Value, size: u64) -> Result<(), String> {
    if item["size"].as_u64() != Some(size) || item["id"].as_str().is_none() {
        Err("OneDriveに保存されたファイルのサイズを確認できません。".into())
    } else {
        Ok(())
    }
}

pub fn upload(settings: &Settings, artifact: &Path, cancel: &AtomicBool) -> Result<(), String> {
    #[cfg(test)]
    if let Some(result) = TEST_UPLOAD.with(|slot| {
        slot.borrow_mut().as_mut().map(|(result, calls)| {
            *calls += 1;
            result.clone()
        })
    }) {
        return result;
    }
    settings.validate()?;
    check_cancel(cancel)?;
    let _lock = credential_lock(settings)?;
    let mut uploader = Uploader {
        http: client()?,
        settings,
        token: String::new(),
        cancel,
        graph: GRAPH.into(),
    };
    uploader.refresh()?;
    personal_drive(&uploader.http, &uploader.token, &uploader.graph)?;
    let url = format!("{}/me/drive/root", uploader.graph);
    let root = response_json(uploader.request(true, |h| h.get(&url))?)?;
    let mut parent = field(&root, "id")?.to_string();
    for part in remote_parts(&settings.remote_folder)? {
        parent = uploader.folder(&parent, part)?;
    }
    uploader.artifact(&parent, artifact)
}

fn credential_lock(settings: &Settings) -> Result<crate::winfs::LockFile, String> {
    crate::winfs::acquire_lock(&token_path(settings)?.with_extension("lock")).map_err(|_| {
        "OneDrive認証情報を使用できません。他の接続・送信が終了してから再実行してください。".into()
    })
}

#[cfg(test)]
thread_local! {
    static TEST_UPLOAD: std::cell::RefCell<Option<(Result<(), String>, usize)>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub fn with_test_upload(result: Result<(), String>, run: impl FnOnce()) -> usize {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_UPLOAD.with(|slot| *slot.borrow_mut() = None);
        }
    }
    TEST_UPLOAD.with(|slot| *slot.borrow_mut() = Some((result, 0)));
    let _reset = Reset;
    run();
    TEST_UPLOAD.with(|slot| slot.borrow().as_ref().unwrap().1)
}

#[cfg(test)]
#[path = "onedrive_tests.rs"]
mod protocol_tests;

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn paths_and_encoding() {
        for path in ["", "/Backup", "a//b", "../b", "a/../b", "a\\b", "a:", "a."] {
            assert!(remote_parts(path).is_err(), "{path}");
        }
        assert_eq!(remote_parts("バックアップ/資料 #1").unwrap().len(), 2);
        assert_eq!(encode("#% /"), "%23%25%20%2F");
        assert_eq!(encode("資料"), "%E8%B3%87%E6%96%99");
    }
    #[test]
    fn dpapi_roundtrip() {
        let encrypted = protect(b"test refresh token", true).unwrap();
        assert_ne!(encrypted, b"test refresh token");
        assert_eq!(protect(&encrypted, false).unwrap(), b"test refresh token");
        assert!(protect(b"broken", false).is_err());
    }
    #[test]
    fn default_disabled_and_size_check() {
        let settings: Settings = serde_json::from_str("{}").unwrap();
        assert!(!settings.enabled);
        assert_eq!(settings.client_id, DEFAULT_CLIENT_ID);
        for json in [r#"{"client_id":""}"#, r#"{"client_id":"  "}"#] {
            let legacy: Settings = serde_json::from_str(json).unwrap();
            assert_eq!(legacy.client_id, DEFAULT_CLIENT_ID);
        }
        let custom: Settings =
            serde_json::from_str(r#"{"client_id":"00000000-0000-0000-0000-000000000001"}"#)
                .unwrap();
        assert_eq!(custom.client_id, "00000000-0000-0000-0000-000000000001");
        assert!(verify_size(&json!({"id":"x", "size":0}), 0).is_ok());
        assert!(verify_size(&json!({"id":"x", "size":10}), 20).is_err());
        assert!(verify_size(&json!({"size":0}), 0).is_err());
    }
}
