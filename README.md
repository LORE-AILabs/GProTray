# GProTray

Windows 11向けの超軽量・Rust製 Logicool G PRO Wireless（HID++ 2.0）タスクトレイ設定ツールです。  
Logicool G HUB を常駐させずに、タスクトレイから最小限のメモリ消費（アイドル時 Working Set 約 9 MB / Private Bytes 約 1.7 MB）でマウス設定を管理できます。

## 主な機能

- **トレイ常駐・イベント駆動監視**: 通常時は通知で状態を更新し、起動・再接続・スリープ復帰後は期限付きで DPI を確認
- **DPI / ポーリングレート変更**: 読み戻し検証付き。トレイで選んだ DPI をマウスとプロファイルごとに保存し、復元時に使用。オンボード初期 DPI はトレイの明示操作で保存可能
- **オンボードプロファイル管理 (`0x8100`)**: スロット 1〜5 の有効化/無効化・プロファイル切替
- **ボタン・プロファイル設定画面**: ネイティブ Win32 ダイアログで、プロファイル名・DPI 1〜5・デフォルトDPI・レート・ボタン 1〜8（標準HIDキー `F1〜F24` / `Page Up` 等 + 修飾キー組合せ）を編集可能
- **簡易RGB設定 (`0x8070` / セクタLED)**: 消灯・カラーサイクル・固定色・ブリージング
- **Windows起動時自動実行**: `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` 登録（管理者権限不要）
- **共存設計**: Windows標準HIDドライバのまま `FILE_SHARE_READ | FILE_SHARE_WRITE` および固有 `SW_ID = 0x0E` を使用し、`WirelessBattery` 等の他ツールと競合しない設計

## ビルド・診断コマンド

```powershell
cargo test --offline
cargo build --release --offline
```

- 読み取り専用プローブは常駐アプリを終了してから `.\target\release\gpro-tray.exe --probe` で実行します。
- `--set-dpi <DPI>` は一時的に変更し、`--set-dpi-persistent <DPI>` は現在のマウス・プロファイルの復元 DPI も更新します。`--set-rate <HZ>` も常駐中は同じワーカーで実行されます。
- 旧バージョンから更新した場合は、使うプロファイルごとにトレイで DPI を選び直してください。旧形式の `preferred_dpi.txt` には割り当て先の情報がありません。

## ライセンス・出典

- 本体ライセンス: [MIT License](LICENSE)
- 参照した MIT ライセンス OSS の帰属表記・許諾表示: [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)

## 免責事項・商標について（Disclaimer & Trademarks）

- 本ソフトウェアは個人開発の**非公式**ツールであり、Logitech Europe S.A. / 株式会社ロジクールとは一切関係ありません。公式サポートの対象外です。
- `Logitech`、`Logicool`、`G PRO`、`G HUB`、`LIGHTSPEED` および各製品名は、Logitech Europe S.A. およびその関連会社の商標または登録商標です。
- オンボードプロファイル編集や簡易RGB設定などはマウス内蔵フラッシュメモリへの書き込みを伴います。事前バックアップ（`%LOCALAPPDATA%\GProTray\backups\`）および CRC / 読み戻し検証を実装していますが、本ソフトウェアの使用により生じたいかなる損害についても作者は責任を負いません（[MIT License](LICENSE) に基づき無保証・自己責任でご利用ください）。

