//! 設定ファイル（`config.json`）の定義・読み書き・検証。

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::paths;

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    Copy,
    #[serde(rename = "7z_Archive")]
    SevenZip,
}

impl Default for Mode {
    /// 既定は 7z 圧縮。クラウド同期先の容量を抑えられ、フォルダ単位で 1 ファイルに
    /// まとまるため同期対象数も減る。
    fn default() -> Self {
        Mode::SevenZip
    }
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Copy => "Copy",
            Mode::SevenZip => "7z_Archive",
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct Target {
    pub name: String,
    pub enabled: bool,
    pub source_dir: String,
    pub destination_dir: String,
    pub mode: Mode,
    pub compression_level: u8,
    /// パスワードを格納した環境変数の「名前」。設定ファイルに平文を書かないための間接参照（FR-27）。
    pub password_env: String,
    pub delete_extraneous: bool,
    pub exclude: Vec<String>,
    pub include_root_files: bool,
    pub git_units: bool,
    pub history_count: u32,
    pub history_days: u32,
    pub history_max_bytes: u64,
    pub onedrive: crate::onedrive::Settings,
}

impl Default for Target {
    fn default() -> Self {
        Self {
            name: "Target1".to_string(),
            enabled: true,
            source_dir: String::new(),
            destination_dir: String::new(),
            mode: Mode::default(),
            compression_level: 5,
            password_env: String::new(),
            delete_extraneous: false,
            exclude: default_exclude_patterns(),
            include_root_files: false,
            git_units: false,
            history_count: 0,
            history_days: 0,
            history_max_bytes: 0,
            onedrive: Default::default(),
        }
    }
}

/// 新規ターゲット・テンプレート設定で使う既定の除外パターン。
///
/// ビルド成果物・中間生成物・OS が自動生成するファイルなど、バックアップ対象に
/// 含めても意味が無く、サイズだけを圧迫するものを既定で除外する。
///
/// パターンにディレクトリの末尾スラッシュ（`target/` 等）は付けない。本ツールの
/// 除外照合はスラッシュを含まないパターンをファイル・ディレクトリ名として扱い、
/// 深さに関わらず一致させる（`globmatch.rs`）。末尾スラッシュを付けると、
/// スラッシュを含む「パス形式パターン」として扱われて厳密一致になり、
/// ディレクトリそのものにも配下のファイルにも一致しなくなってしまう。
pub fn default_exclude_patterns() -> Vec<String> {
    [
        "node_modules",
        ".git",
        "Thumbs.db",
        "desktop.ini",
        "~$*",
        "*.tmp",
        "target",
        "src-tauri/target",
        "dist",
        "build",
        "*.exe",
        "*.dll",
        "*.so",
        "*.pdb",
        ".DS_Store",
        "tmp",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct Config {
    pub version: u32,
    pub staging_dir: String,
    pub log_dir: String,
    pub log_retention_days: u32,
    pub cache_file: String,
    pub status_file: String,
    pub seven_zip_path: String,
    pub verify_destination: bool,
    pub verify_archive: bool,
    pub deep_verify: bool,
    pub stale_warning_days: u32,
    pub schedule_time: String,
    /// 除外ディレクトリの中に入って「除外前の総ファイル数」を正確に数えるか。
    /// `node_modules` のような巨大ディレクトリでは列挙コストがかかるため既定は無効。
    pub count_excluded_files: bool,
    pub exclude_codex_sandbox_offline: bool,
    pub targets: Vec<Target>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            version: 1,
            staging_dir: String::new(),
            log_dir: "logs".to_string(),
            log_retention_days: 30,
            cache_file: "cache.json".to_string(),
            status_file: "status.json".to_string(),
            seven_zip_path: String::new(),
            verify_destination: true,
            verify_archive: true,
            deep_verify: false,
            stale_warning_days: 3,
            schedule_time: "03:00".to_string(),
            count_excluded_files: false,
            exclude_codex_sandbox_offline: false,
            targets: Vec::new(),
        }
    }
}

impl Config {
    /// 初回起動時に生成するテンプレート。
    pub fn template() -> Self {
        let mut c = Config::default();
        let home = std::env::var("USERPROFILE").unwrap_or_else(|_| r"C:\Users\User".to_string());
        c.targets.push(Target {
            name: "WorkData".to_string(),
            enabled: false,
            source_dir: format!(r"{home}\Documents\WorkData"),
            destination_dir: format!(r"{home}\Box\Backup"),
            mode: Mode::SevenZip,
            compression_level: 5,
            password_env: String::new(),
            delete_extraneous: false,
            exclude: default_exclude_patterns(),
            ..Target::default()
        });
        c
    }

    pub fn log_dir_path(&self, base: &Path) -> PathBuf {
        paths::resolve(base, &self.log_dir)
    }

    pub fn cache_path(&self, base: &Path) -> PathBuf {
        paths::resolve(base, &self.cache_file)
    }

    pub fn status_path(&self, base: &Path) -> PathBuf {
        paths::resolve(base, &self.status_file)
    }

    /// 作業領域。未指定なら `%LOCALAPPDATA%\AutoBackup\staging`。
    pub fn staging_path(&self, base: &Path) -> PathBuf {
        let root = if self.staging_dir.trim().is_empty() {
            let local = std::env::var("LOCALAPPDATA")
                .map(PathBuf::from)
                .unwrap_or_else(|_| std::env::temp_dir());
            local.join("AutoBackup").join("staging")
        } else {
            paths::resolve(base, &self.staging_dir)
        };
        root.join("autobackup-owned-v1")
    }

    pub fn lock_path(&self, base: &Path) -> PathBuf {
        base.join("autobackup.lock")
    }

    /// 設定の妥当性検証（FR-132）。エラーメッセージの一覧を返す。空なら妥当。
    pub fn validate(&self, base: &Path) -> Vec<String> {
        let mut errs = Vec::new();
        let staging = self.staging_path(base);

        if self.targets.is_empty() {
            errs.push("ターゲットが 1 つも定義されていません。".to_string());
        }

        let mut seen_names = Vec::new();
        for (i, t) in self.targets.iter().enumerate() {
            if t.onedrive.enabled {
                if let Err(e) = t.onedrive.validate() {
                    errs.push(format!("ターゲット「{}」: {e}", t.name));
                }
            }
            let label = if t.name.trim().is_empty() {
                format!("ターゲット #{}", i + 1)
            } else {
                format!("ターゲット「{}」", t.name)
            };

            if t.name.trim().is_empty() {
                errs.push(format!("{label}: 名前が空です。"));
            } else if seen_names.contains(&t.name.to_lowercase()) {
                errs.push(format!("{label}: 名前が重複しています。"));
            } else {
                seen_names.push(t.name.to_lowercase());
            }

            if t.source_dir.trim().is_empty() {
                errs.push(format!("{label}: バックアップ元が未設定です。"));
                continue;
            }
            if t.destination_dir.trim().is_empty() {
                errs.push(format!("{label}: バックアップ先が未設定です。"));
                continue;
            }

            let src = PathBuf::from(&t.source_dir);
            let dst = PathBuf::from(&t.destination_dir);

            if !src.is_absolute() || !dst.is_absolute() {
                errs.push(format!(
                    "{label}: バックアップ元と先は絶対パスで指定してください。"
                ));
            }
            if paths::is_within(&src, &staging)
                || paths::is_within(&staging, &src)
                || paths::is_within(&staging, &dst)
            {
                errs.push(format!(
                    "{label}: 専用作業領域とバックアップ元・先が重複しています。"
                ));
            }
            if t.include_root_files && src.join("__root_files__").exists() {
                errs.push(format!(
                    "{label}: __root_files__ は直下ファイル保存用の予約名です。"
                ));
            }

            if t.enabled && !src.is_dir() {
                errs.push(format!(
                    "{label}: バックアップ元が存在しないか、ディレクトリではありません: {}",
                    src.display()
                ));
            }
            if paths::is_within(&src, &dst) || paths::is_within(&dst, &src) {
                errs.push(format!(
                    "{label}: バックアップ元と先が同一、または包含関係にあります。"
                ));
            }
            if paths::is_within(&dst, &staging) {
                errs.push(format!(
                    "{label}: 作業領域 ({}) がバックアップ先の配下にあります。同期対象外の場所を指定してください。",
                    staging.display()
                ));
            }
            if t.compression_level > 9 {
                errs.push(format!("{label}: 圧縮レベルは 0〜9 で指定してください。"));
            }
        }

        if !is_valid_hhmm(&self.schedule_time) {
            errs.push("実行時刻は HH:MM 形式で指定してください。".to_string());
        }

        errs.extend(self.destination_collisions());
        for (i, a) in self
            .targets
            .iter()
            .enumerate()
            .filter(|(_, t)| t.enabled && t.onedrive.enabled)
        {
            for b in self
                .targets
                .iter()
                .skip(i + 1)
                .filter(|t| t.enabled && t.onedrive.enabled)
            {
                if a.onedrive
                    .client_id
                    .eq_ignore_ascii_case(&b.onedrive.client_id)
                {
                    let a_path = a.onedrive.remote_folder.to_lowercase();
                    let b_path = b.onedrive.remote_folder.to_lowercase();
                    if a_path == b_path
                        || a_path.starts_with(&format!("{b_path}/"))
                        || b_path.starts_with(&format!("{a_path}/"))
                    {
                        errs.push(format!("ターゲット「{}」と「{}」のOneDrive保存先が重複しています。保存先を分けてください。", a.name, b.name));
                    }
                }
            }
        }
        for a in self.targets.iter().filter(|t| t.enabled) {
            for b in self
                .targets
                .iter()
                .filter(|t| t.enabled && t.name != a.name)
            {
                let dst = Path::new(&a.destination_dir);
                let src = Path::new(&b.source_dir);
                if !a.destination_dir.is_empty()
                    && !b.source_dir.is_empty()
                    && (paths::is_within(src, dst) || paths::is_within(dst, src))
                {
                    errs.push(format!(
                        "ターゲット「{}」の宛先と「{}」の元が重複しています。",
                        a.name, b.name
                    ));
                }
            }
        }

        errs
    }

    /// 異なるターゲット間でバックアップ先が重複・包含関係にないかを検出する。
    ///
    /// 元フォルダが違っていても、宛先ディレクトリが同じ（または入れ子）だと、
    /// 両ターゲットの直下に同名のサブフォルダがあった場合に一方がもう一方を
    /// 静かに上書きする。宛先検証（FR-40〜45）はこの上書きを「異常」として検出は
    /// できるが、原因が「他ターゲットによる上書き」だとは分からず、双方が互いを
    /// 上書きし直す振動状態に陥る。設定の時点で防ぐ。
    ///
    /// `validate()` の一部としてだけでなく、CLI 実行前の致命的エラー判定にも
    /// 単独で使う（実害がデータ上書きと確定しているため、他の警告と違い実行を
    /// 止める）。
    pub fn destination_collisions(&self) -> Vec<String> {
        let mut errs = Vec::new();
        for i in 0..self.targets.len() {
            for j in (i + 1)..self.targets.len() {
                let a = &self.targets[i];
                let b = &self.targets[j];
                if a.destination_dir.trim().is_empty() || b.destination_dir.trim().is_empty() {
                    continue;
                }
                let da = PathBuf::from(&a.destination_dir);
                let db = PathBuf::from(&b.destination_dir);
                if paths::is_within(&da, &db) || paths::is_within(&db, &da) {
                    errs.push(format!(
                        "ターゲット「{}」と「{}」のバックアップ先が同一または包含関係にあります \
                         ({} / {})。元フォルダが異なっていても、同名のサブフォルダがあると\
                         一方がもう一方を上書きします。バックアップ先を分けてください。",
                        a.name, b.name, a.destination_dir, b.destination_dir
                    ));
                }
            }
        }
        errs
    }

    pub fn load(path: &Path) -> Result<Config, String> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("設定ファイルを読み込めません ({}): {e}", path.display()))?;
        serde_json::from_str(&text)
            .map_err(|e| format!("設定ファイルの解析に失敗しました ({}): {e}", path.display()))
    }

    /// 一時ファイル + リネームによる原子的保存（FR-133）。
    pub fn save(&self, path: &Path) -> Result<(), String> {
        save_json_atomically(path, self)
    }
}

pub fn is_valid_hhmm(s: &str) -> bool {
    let mut it = s.split(':');
    let (Some(h), Some(m), None) = (it.next(), it.next(), it.next()) else {
        return false;
    };
    if h.is_empty() || h.len() > 2 || m.len() != 2 {
        return false;
    }
    match (h.parse::<u32>(), m.parse::<u32>()) {
        (Ok(h), Ok(m)) => h < 24 && m < 60,
        _ => false,
    }
}

/// JSON を一時ファイルへ書いてからリネームする。書きかけの状態が最終名で見えることがない。
pub fn save_json_atomically<T: serde::Serialize>(path: &Path, value: &T) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("ディレクトリを作成できません ({}): {e}", dir.display()))?;
    }
    let text =
        serde_json::to_string_pretty(value).map_err(|e| format!("JSON へ変換できません: {e}"))?;
    let tmp = path.with_file_name(format!(
        "{}{}",
        path.file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default(),
        crate::winfs::TEMP_SUFFIX
    ));
    std::fs::write(&tmp, text.as_bytes())
        .map_err(|e| format!("書き込みに失敗しました ({}): {e}", tmp.display()))?;
    crate::winfs::replace_atomically(&tmp, path)
        .map_err(|e| format!("保存に失敗しました ({}): {e}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn staging_is_owned_subdirectory_and_rejects_source_overlap() {
        let mut c = Config::template();
        c.staging_dir = r"C:\work".into();
        assert_eq!(
            c.staging_path(Path::new(r"C:\tool")),
            PathBuf::from(r"C:\work\autobackup-owned-v1")
        );
        c.targets[0].source_dir = r"C:\work".into();
        c.targets[0].destination_dir = r"C:\backup".into();
        assert!(c
            .validate(Path::new(r"C:\tool"))
            .iter()
            .any(|s| s.contains("専用作業領域")));
    }

    #[test]
    fn default_exclude_patterns_have_no_trailing_slash() {
        // globmatch はスラッシュを含むパターンをパスとして厳密一致させるため、
        // "target/" のような末尾スラッシュは付けてはいけない（ディレクトリにも
        // 配下ファイルにも一致しなくなる）。
        for p in default_exclude_patterns() {
            assert!(
                !p.ends_with('/'),
                "末尾スラッシュ付きパターンが残っている: {p}"
            );
        }
    }

    #[test]
    fn default_exclude_patterns_include_requested_entries() {
        let list = default_exclude_patterns();
        for expected in [
            "target",
            "src-tauri/target",
            "dist",
            "build",
            "*.exe",
            "*.dll",
            "*.so",
            "*.pdb",
            ".DS_Store",
            "Thumbs.db",
            "tmp",
        ] {
            assert!(list.contains(&expected.to_string()), "missing: {expected}");
        }
    }

    #[test]
    fn new_target_and_template_use_default_excludes() {
        assert_eq!(Target::default().exclude, default_exclude_patterns());
        assert_eq!(
            Config::template().targets[0].exclude,
            default_exclude_patterns()
        );
    }

    #[test]
    fn mode_serializes_with_legacy_names() {
        assert_eq!(serde_json::to_string(&Mode::Copy).unwrap(), "\"Copy\"");
        assert_eq!(
            serde_json::to_string(&Mode::SevenZip).unwrap(),
            "\"7z_Archive\""
        );
    }

    #[test]
    fn config_roundtrip() {
        let c = Config::template();
        let s = serde_json::to_string(&c).unwrap();
        let back: Config = serde_json::from_str(&s).unwrap();
        assert_eq!(back.targets.len(), 1);
        assert_eq!(back.targets[0].mode, Mode::SevenZip);
        assert_eq!(back.log_retention_days, 30);
    }

    #[test]
    fn missing_fields_fall_back_to_defaults() {
        let c: Config = serde_json::from_str("{}").unwrap();
        assert_eq!(c.log_dir, "logs");
        assert!(c.verify_destination);
        assert!(!c.exclude_codex_sandbox_offline);
    }

    #[test]
    fn validate_detects_nested_source_and_dest() {
        let base = Path::new(r"C:\tool");
        let mut c = Config::default();
        c.targets.push(Target {
            name: "T".into(),
            enabled: false,
            source_dir: r"C:\data".into(),
            destination_dir: r"C:\data\backup".into(),
            ..Default::default()
        });
        let errs = c.validate(base);
        assert!(errs.iter().any(|e| e.contains("包含関係")));
    }

    #[test]
    fn validate_detects_destination_collision_between_targets() {
        let base = Path::new(r"C:\tool");
        let mut c = Config::default();
        c.targets.push(Target {
            name: "A".into(),
            enabled: false,
            source_dir: r"C:\dataA".into(),
            destination_dir: r"C:\backup".into(),
            ..Default::default()
        });
        c.targets.push(Target {
            name: "B".into(),
            enabled: false,
            source_dir: r"C:\dataB".into(), // 元は別。にもかかわらず先が衝突する
            destination_dir: r"C:\backup".into(),
            ..Default::default()
        });
        let errs = c.validate(base);
        assert!(
            errs.iter()
                .any(|e| e.contains('A') && e.contains('B') && e.contains("バックアップ先")),
            "{errs:?}"
        );
    }

    #[test]
    fn validate_detects_nested_destination_collision() {
        let base = Path::new(r"C:\tool");
        let mut c = Config::default();
        c.targets.push(Target {
            name: "Parent".into(),
            enabled: false,
            source_dir: r"C:\dataA".into(),
            destination_dir: r"C:\backup".into(),
            ..Default::default()
        });
        c.targets.push(Target {
            name: "Child".into(),
            enabled: false,
            source_dir: r"C:\dataB".into(),
            destination_dir: r"C:\backup\sub".into(),
            ..Default::default()
        });
        let errs = c.validate(base);
        assert!(errs.iter().any(|e| e.contains("バックアップ先")));
    }

    #[test]
    fn validate_allows_distinct_destinations() {
        let base = Path::new(r"C:\tool");
        let mut c = Config::default();
        c.targets.push(Target {
            name: "A".into(),
            enabled: false,
            source_dir: r"C:\dataA".into(),
            destination_dir: r"C:\backupA".into(),
            ..Default::default()
        });
        c.targets.push(Target {
            name: "B".into(),
            enabled: false,
            source_dir: r"C:\dataB".into(),
            destination_dir: r"C:\backupB".into(),
            ..Default::default()
        });
        let errs = c.validate(base);
        assert!(!errs.iter().any(|e| e.contains("バックアップ先が同一")));
    }

    #[test]
    fn hhmm_validation() {
        assert!(is_valid_hhmm("03:00"));
        assert!(is_valid_hhmm("23:59"));
        assert!(!is_valid_hhmm("24:00"));
        assert!(!is_valid_hhmm("3:0:0"));
        assert!(!is_valid_hhmm("abc"));
    }
}
