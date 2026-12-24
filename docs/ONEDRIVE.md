# 個人用 OneDrive

## 初回設定

v1.2.2からクライアントIDの既定値は `dd948c72-058f-4c56-83d2-5b4a71babf30` です。この登録済みアプリを使用する場合、新しくアプリを登録する必要はありません。AutoBackupでOneDriveを有効にし、保存先を指定して「接続」からサインインしてください。既存設定のIDが未指定・空欄なら既定値を使用し、別のIDが設定済みなら保持します。以下のアプリ登録手順は独自のIDを使う場合に実施します。

アプリ登録の手順1〜3は [登録スクリプト](https://github.com/KotorinChunChun/AutoBackup/blob/main/dev/scripts/Register-OneDriveApp.ps1) で自動化できます。Azure CLIをインストールし、登録先EntraテナントのIDを指定して実行してください。ブラウザ認証後、アプリ作成・個人アカウント対応・パブリッククライアント設定・委任権限の設定まで行い、クライアントIDを表示します。

```powershell
winget install --exact --id Microsoft.AzureCLI
# インストール後、新しいpwshで実行
cd C:\develop\AutoBackup
pwsh -File .\dev\scripts\Register-OneDriveApp.ps1 -TenantId '登録先テナントのGUID'
```

ブラウザが開かない場合は `-UseDeviceCode` を付けてください。登録先テナントにアプリを登録できるアカウントが必要です。OneDriveを使う個人アカウントの認証・同意は、登録後のAutoBackup「接続」で別途行います。同名アプリが1件あれば必要な構成を確認して再利用し、構成不一致や複数件の場合は停止します。新規作成には別の `-DisplayName` を指定できます。並列で実行しないでください。

以下は管理センターで手動登録する場合の手順です。

1. Microsoft Entra 管理センターの「アプリの登録」でアプリを登録します。サポートされるアカウントの種類に「個人用 Microsoft アカウント」を含めてください。
2. 登録したアプリの「認証」で「パブリック クライアント フローを許可する」を有効にします。クライアントシークレットは作成しません。
3. Microsoft Graph の委任されたアクセス許可 `Files.ReadWrite` を設定します。本アプリはサインイン時に `Files.ReadWrite` と `offline_access` を要求します。
4. AutoBackup の設定で対象ターゲットを開き、「OneDrive」の「アップロードする」を有効にします。「クライアントID」にアプリケーション（クライアント）IDを入力します。
5. 「OneDrive 保存先」に `AutoBackup/WorkData` のようにOneDriveルートからの相対パスを指定します。区切りは `/`。先頭・末尾の `/` は付けません。ターゲットごとに異なるフォルダを指定してください。
6. 「接続」を押し、「サインイン画面」を開き、表示されたコードを入力して個人用Microsoftアカウントで認証・同意します。「接続しました。」の表示後、設定を保存します。

登録操作に必要なMicrosoft側の環境・権限がない場合は、利用可能なアプリ登録を用意する必要があります。Microsoft 365 Personal の契約自体がクライアントIDを発行するわけではありません。

コマンドラインでも同じ接続ができます。設定ファイルは先に保存してください。

```powershell
cd C:\develop\AutoBackup
cargo run -- --onedrive-login --target WorkData --config C:\BackupTool\config.json
```

`consumers` エンドポイントを使用し、接続時・送信前にOneDriveが `personal` であることを確認します。組織アカウントのOneDriveには送信しません。同じWindowsユーザー・クライアントIDの接続情報は共通です。同じIDで別アカウントに再接続すると、そのIDを使うターゲット全ての送信アカウントが切り替わります。

## 設定例

既存の `targets[]` の各要素に次の設定が加わります。省略時は無効です。

```json
"onedrive": {
  "enabled": true,
  "client_id": "登録したアプリケーションID",
  "remote_folder": "AutoBackup/WorkData"
}
```

「バックアップ先」は従来どおりローカルの成果物保存先です。ローカル成果物を作成・検証した後、OneDriveへ送信します。Copyの `ProjectA` は `AutoBackup/WorkData/ProjectA/`、7zは `AutoBackup/WorkData/ProjectA.7z` に保存します。直下ファイルの成果物にも対応します。

## 動作と制限

- 同名ファイルは置換します。OneDrive保存先は本アプリ専用にしてください。同じクライアントIDのターゲット間では保存先の重複・包含関係を拒否します。異なるクライアントIDが同じアカウントを指すかは設定だけでは判定できません。
- 毎回、成功したローカル成果物全体を送信します。Copyでは成果物フォルダ内に残っているファイルも含みます。`delete_extraneous` 無効時にローカルに残った旧ファイルも送信されます。クラウド上の余分なファイルの削除・世代整理は行いません。
- ローカル旧世代の `.autobackup-history` と失敗した成果物は送信しません。Copyの空フォルダ・空ファイルにも対応します。リンク・再解析ポイントは拒否します。
- 大容量ファイルは5 MiBずつ送信し、最終応答のファイルID・サイズを確認します。クラウド内容の再ダウンロードによるハッシュ検証は行いません。
- 429および一時的なサーバー障害は最大3回再試行します。長い待機要求・容量不足・通信切断・セッション不整合は失敗として記録し、次回バックアップで最初から再送信します。プロセスをまたぐ分割送信の途中再開は行いません。
- ローカルで変更なしでもアップロードを実行します。通信量は毎回発生します。送信失敗時は終了コード1となり、ローカル成果物は保持します。Copyはファイル単位で反映されるため、途中失敗するとクラウド側は一部更新された状態です。
- ドライランは送信予定のみを記録し、認証情報の読書き・ネットワーク要求は行いません。中断はファイル間・分割送信間・再試行待機中に確認します。進行中のHTTP要求は最大120秒、セッション取消は最大10秒待つ場合があります。
- 更新トークンは `%LOCALAPPDATA%\AutoBackup\OneDrive\<client-id>.bin` にWindows DPAPI（現在のユーザー）で暗号化して保存します。設定・ログにはトークンやアップロードURLを記録しません。タスク実行も接続時と同じWindowsユーザーで行ってください。
- 権限取り消し・認証期限切れの場合は再度「接続」してください。接続を無効にする場合は「アップロードする」をオフにします。Microsoft側の同意取り消しはアカウント管理画面で行えます。

## 実アカウントでの受け入れ確認（未実施）

出典: [v1.2.0実装報告](../dev/v1.2.0-imp.md)。実アカウントの認証・送信は登録情報が未提供のため未実施です。ローカルHTTPによる自動試験とは区別します。

1. 専用の小さなテスト元・ローカル保存先・OneDrive保存先を指定して接続する。
2. Copyで日本語ファイル・空ファイル・空フォルダを送信し、OneDrive Web上で内容と配置を確認する。
3. 7zで5 MiBを超える成果物を送信し、Webから取得して内容を確認する。
4. 変更なしの再実行と、送信失敗後の再実行で成果物が送信されることを確認する。
5. `--run --dry-run` でクラウド・認証情報に変更がないことを確認し、接続時と同じユーザーのタスク実行も確認する。

## Microsoft公式資料

- [アプリ登録](https://learn.microsoft.com/en-us/graph/auth-register-app-v2)
- [デバイスコード認証](https://learn.microsoft.com/en-us/entra/identity-platform/v2-oauth2-device-code)
- [分割アップロード](https://learn.microsoft.com/en-us/graph/api/driveitem-createuploadsession?view=graph-rest-1.0)
