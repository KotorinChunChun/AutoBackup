# 開発手順

Windows と Rust MSVC ツールチェーンを使用します。

```powershell
cd C:\develop\KotorinToys\tools\AutoBackup
cargo fmt --check
cargo test --locked
cargo build --release --locked
```

成果物は target/release/autobackup.exe です。依存取得には初回ネットワーク接続が必要です。
通常 GUI のデバッグ起動は `cargo run`、非表示実行は `cargo run -- --run --hide --config <設定ファイル>` です。
非表示動作そのものを調べる場合は生成した exe を直接起動してください。

main.rs が引数・実行結果判定、gui.rs が結果画面、schedtask.rs がタスク登録定義です。
Windows GUI サブシステムで起動時のコンソール生成を防ぎ、通常 CLI の場合だけ親コンソールへ接続します。
警告・エラー件数も表示判定に含め、終了コード自体の互換性は維持します。

## KotorinToys 管理用セットアップ

親リポジトリのルートで `./tools/AutoBackup/dev/scripts/Build-ManagedInstaller.ps1 -KotorinToysRoot $PWD` を実行します。出力先の AutoBackup-packages.json とセットアップ、SHA256SUMS を同一の GitHub Release に添付します。インストール時に本体が SHA-256 を照合します。

## OneDrive の実装・検証

`onedrive.rs` は個人アカウント認証・DPAPI保護・Graph送信、`onedrive_tests.rs` はローカルHTTPサーバーによる分割送信・ヘッダー・エラー応答試験です。`feature_tests.rs` では送信失敗後にローカルキャッシュがあっても再送することと、ドライランで送信しないことを検証します。

`cargo test --locked` は実アカウントには接続しません。アプリ登録と実OneDriveでの受け入れ確認は [OneDrive手順](ONEDRIVE.md)を参照してください。追加試験の一時データは `dev/temp/` に置きます。

## v1.1.0 の検証

```powershell
pwsh -NoProfile -File dev/testing/Verify-Features.ps1
pwsh -NoProfile -File dev/testing/Measure-Backup.ps1 -FileCount 2000 -Mode Copy
pwsh -NoProfile -File dev/testing/Measure-Backup.ps1 -FileCount 2000 -Mode 7z_Archive
```

上記スクリプトは `dev/temp/` に合成データを生成し、稼働中のタスクや配布先を変更しません。
`feature_tests.rs` はバックアップ実行経路の回帰試験、`generations.rs` は世代管理、`restore.rs` は別フォルダへの復元です。
GUIの描画試験はeguiの760×520／1020×740で新パネルの描画と表示文字列を検証します。OSの選択ダイアログや実ユーザー操作の試験とは区別してください。

通常GUIと結果ウィンドウの非表示生成・待機・終了を確認する場合:

```powershell
pwsh -NoProfile -File dev/testing/Verify-Windows.ps1
```
