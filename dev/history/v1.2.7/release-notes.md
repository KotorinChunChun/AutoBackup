AutoBackup は変更のあったフォルダーをコピーまたは7z形式で保存する Windows 用バックアップツールです。初回は対象と保存先を指定し、ドライランで処理予定を確認できます。

[アプリの概要・使い方（README）](https://github.com/KotorinChunChun/AutoBackup/blob/v1.2.7/README.md)

## ダウンロード

Windows 11 x64 用です。7z形式の圧縮・復元には別途7-Zip、タスク診断にはPowerShell 7が必要です。保守用の .NET ランタイムは同梱しています。

- `AutoBackup-1.2.7-setup.exe` は単体でも実行できるKotorinToys管理用インストーラーです。
- `AutoBackup-packages.json` はKotorinToys用の配布台帳です。
- `SHA256SUMS` でダウンロードしたファイルを照合できます。

## インストール・更新

KotorinToys 0.1.29 の一覧で AutoBackup を選んでインストールするか、セットアップを直接実行してください。自動起動は初期状態でオフです。サインイン時に無表示で待機する設定と、指定時刻にバックアップする日次予約は別に設定します。

既存のMSIX版や手動配置の設定と履歴は自動移行しません。同名の日次タスクは登録時に置き換わるため、既存の実行先を確認してください。削除前にこの版で登録した日次タスクを解除してください。

## 署名と確認範囲

セットアップは未署名です。導入、画面表示、管理起動、停止、削除時の設定保持を確認しました。実際のサインイン時の起動、実アカウントへのOneDrive送信は未確認です。

## 主な変更

- KotorinToysからのインストール、無表示起動、画面表示、正常終了に対応しました。
- コピーと7z保存、変更検出、世代管理、復元に対応しています。

## 関連リンク

- [使い方](https://github.com/KotorinChunChun/AutoBackup/blob/v1.2.7/README.md)
- [Microsoft Edgeでのダウンロード手順（未署名のインストーラーを含む）](https://github.com/KotorinChunChun/KotorinToys/blob/main/docs/github-release-download-edge.md)
- [不具合報告](https://github.com/KotorinChunChun/AutoBackup/issues)
