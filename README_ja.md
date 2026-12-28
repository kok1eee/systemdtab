# sdtab

[English](README.md)

systemd のユーザータイマーとサービスを crontab のように管理するCLIツール。

```bash
# タイマーを追加（cron構文）
sdtab add "0 9 * * *" "uv run ./report.py"

# 常駐サービスを追加
sdtab add "@service" "node server.js" --restart on-failure

# 一覧表示
sdtab list
```

```
NAME    TYPE     SCHEDULE     COMMAND               STATUS
report  timer    0 9 * * *    uv run ./report.py    Tue 2026-03-03 09:00:00 JST
web     service  @service     node server.js        ● active
  Web Server
```

## 特徴

- **cron構文** — おなじみの `* * * * *` 形式で、systemd の OnCalendar に自動変換
- **常駐サービス** — `@service` でリスタートポリシー付きのデーモンを作成
- **リソース制限** — メモリ・CPU・I/O の上限をユニットごとに設定
- **エクスポート/インポート** — `sdtab export` で TOML に書き出し、`sdtab apply` で別マシンに復元
- **失敗通知** — ユニット失敗時に Slack webhook で通知（`OnFailure=` メカニズム）
- **色付きステータス** — `● active`（緑）、`● failed`（赤）、`○ inactive`（黄）で一目瞭然。description はグレーのサブラインで表示。パイプ時は自動で色なし
- **systemd 以外の依存なし** — データベースもデーモンも不要、ユニットファイルだけ

## インストール

```bash
# プリビルド静的バイナリ（Rust不要。arm64 は sdtab-aarch64-linux-musl）
curl -L https://github.com/kok1eee/systemdtab/releases/latest/download/sdtab-x86_64-linux-musl \
  -o ~/.local/bin/sdtab && chmod +x ~/.local/bin/sdtab
# sha256 とビルド来歴 attestation の確認:
#   curl -L .../sdtab-x86_64-linux-musl.sha256
#   gh attestation verify ~/.local/bin/sdtab --repo kok1eee/systemdtab

# または Cargo 経由
cargo install systemdtab

# またはソースからビルド
git clone https://github.com/kok1eee/systemdtab
cd systemdtab
cargo build --release
cp target/release/sdtab ~/.local/bin/
```

### 必要環境

- **systemd 244+** が動作する Linux（ユーザーセッション限定 — システムレベルのユニットは非対応）
- `~/.local/bin` が `$PATH` に含まれていること

一部オプションはより新しい systemd が必要です：

| オプション | 必要バージョン | 備考 |
|-----------|--------------|------|
| `--memory-max` | systemd 244+ かつ cgroups v2 | `MemoryMax=` ディレクティブ |
| `--cpu-quota` | systemd 244+ かつ cgroups v2 | `CPUQuota=` ディレクティブ |
| `--io-weight` | systemd 247+ かつ cgroups v2 | `IOWeight=` ディレクティブ |
| `--log-level-max` | systemd 239+ | `LogLevelMax=` ディレクティブ |

> cgroups v2 はカーネルの機能であり、systemd のバージョンだけでは決まりません。確認: `test -f /sys/fs/cgroup/cgroup.controllers && echo v2 || echo v1`

> **Amazon Linux 2**（systemd 219）は**非対応**です。cgroups v2 および必要なディレクティブが不足しています。**Amazon Linux 2023**（systemd 252）以降を使用してください。

> **注意**: sdtab は **ユーザーレベル** のユニットのみを管理します（`systemctl --user`）。root 権限が必要なシステムサービスの作成・管理はできません。`loginctl enable-linger` が失敗する場合は、システム管理者にリンガーの有効化を依頼してください。

## クイックスタート

```bash
# 初期化（linger有効化、設定ディレクトリ作成）
sdtab init

# オプション: Slack 失敗通知を設定
sdtab init --slack-webhook "https://hooks.slack.com/services/T.../B.../xxx"

# 毎日9時に実行するタスクを追加
sdtab add "0 9 * * *" "./backup.sh" --name backup --memory-max 512M

# 常駐サービスを追加
sdtab add "@service" "node dist/index.js" --name web --restart on-failure --env-file .env

# 状態を確認
sdtab list
sdtab status backup

# ログを確認
sdtab logs web -f

# 設定をファイルにエクスポート
sdtab export -o Sdtabfile.toml

# ファイルから設定を適用（別マシンで）
sdtab apply Sdtabfile.toml --dry-run
sdtab apply Sdtabfile.toml
```

## コマンド一覧

| コマンド | 説明 |
|---------|------|
| `sdtab init [--slack-webhook URL] [--slack-mention USER_ID] [--on-failure-command PATH]` | linger 有効化 + ディレクトリ作成 + 失敗通知設定 |
| `sdtab add "<schedule>" "<command>" [--dry-run]` | タイマーを追加 |
| `sdtab add "@service" "<command>" [--dry-run]` | 常駐サービスを追加 |
| `sdtab list [--json] [--sort time\|name]` | 管理中のタイマー・サービス一覧（デフォルト: 次回実行時刻順） |
| `sdtab status <name>` | 詳細ステータス表示（次回5回分の実行時刻付き） |
| `sdtab edit <name>` | $EDITOR でユニットファイルを編集（下記注意参照） |
| `sdtab logs <name> [-f] [-n N] [-p PRIO] [--since SPEC]` | ログ表示（journalctl） |
| `sdtab logs --all [--failed] [--since SPEC]` | 全 sdtab ユニットのログを横断表示（`--failed` で failed のみ） |
| `sdtab restart <name>` | サービスを再起動 |
| `sdtab run <name>` | ユニットを手動で即時実行（タイマーのスケジュールはそのまま） |
| `sdtab enable <name>` | タイマー・サービスを有効化 |
| `sdtab disable <name>` | 一時停止（ファイルは保持） |
| `sdtab remove <name>` | 停止・無効化してユニットファイルを削除 |
| `sdtab export [-o <file>]` | 設定を TOML でエクスポート |
| `sdtab apply <file> [--prune] [--dry-run] [--drop-notify]` | TOML から一括適用 |
| `sdtab doctor` | 健全性チェック（linger / ユニットディレクトリ / systemctl / config / failed ユニット） |
| `sdtab completions {bash\|zsh\|fish}` | シェル補完スクリプト出力（ユニット名の動的補完付き） |

> `sdtab remove` は実行中のユニットを停止・無効化してからファイルを削除します。`sdtab apply --prune` は `sdtab-` プレフィックス付きのユニットのみを削除対象とし、手動で作成した systemd ユニットには影響しません。

> **`sdtab edit` の注意**: sdtab はメタデータ（元の cron 式、コマンドなど）をサービスファイルの先頭にコメントとして保存しています（`# sdtab:cron=`, `# sdtab:command=`）。編集時にこのコメントを削除すると、`sdtab list` や `sdtab export` で該当フィールドが `?` 表示になります。ユニット自体の動作には影響しません。

> `sdtab apply` は変更されたユニットを**停止せずにファイルを上書き → daemon-reload** で更新します。restart が必要なユニットだけを再起動します: サービスの description のみの変更は restart をスキップ、タイマーのサービス側変更（コマンド、env など）は次回トリガーで反映されるため timer の restart は不要です。

> `sdtab init --install-skill` は [Claude Code](https://docs.anthropic.com/en/docs/claude-code) のスキルファイルを `~/.claude/commands/sdtab.md` にインストールします（opt-in）。どのプロジェクトからでも `/sdtab` コマンドを使えるようにします。

## スケジュール構文

標準的な cron 式と便利なショートカット:

| 式 | 意味 |
|---|------|
| `*/5 * * * *` | 5分ごと |
| `0 9 * * *` | 毎日 9:00 |
| `0 9 * * Mon-Fri` | 平日 9:00 |
| `@daily` | 1日1回（深夜0時） |
| `@daily/9` | 毎日 9:00 |
| `@daily/9:30` | 毎日 9:30 |
| `@hourly` | 1時間ごと |
| `@hourly/8-21` | 毎時、8:00-21:00の間に限定 |
| `@manual` | 手動起動専用（timer ユニットを作らず `sdtab run <name>` で実行） |
| `@reboot` | システム起動時 |
| `@mon/13` | 毎週月曜 13:00 |
| `@tue/18` | 毎週火曜 18:00 |
| `@weekly/Mon,Wed` | 毎週月曜と水曜 |
| `@1st/8` | 毎月1日 8:00 |
| `@20th/8` | 毎月20日 8:00 |
| `@26th/11:30` | 毎月26日 11:30 |
| `@service` | 常駐サービス（タイマーではない） |

曜日は英語略称（`@mon`, `@tue`, ..., `@sun`）、日付は英語序数（`@1st`, `@2nd`, `@20th`, `@26th`）で指定。`/` は「この時刻に」を意味する。

## add オプション

| オプション | 説明 |
|-----------|------|
| `--name <name>` | ユニット名（省略時はコマンドから自動生成） |
| `--workdir <path>` | 作業ディレクトリ（省略時はカレント） |
| `--description <text>` | 説明文 |
| `--env-file <path>` | 環境変数ファイル |
| `--restart <policy>` | `always` / `on-failure` / `no`（サービスのみ、デフォルト: `always`） |
| `--memory-max <size>` | メモリ上限（例: `512M`, `1G`） |
| `--cpu-quota <percent>` | CPU使用率上限（例: `50%`, `200%`） |
| `--io-weight <N>` | I/O優先度: 1-10000（デフォルト: 100） |
| `--timeout-stop <duration>` | 停止タイムアウト（例: `30s`） |
| `--exec-start-pre <cmd>` | ExecStart 前に実行するコマンド |
| `--exec-stop-post <cmd>` | プロセス停止後に実行するコマンド |
| `--log-level-max <level>` | 保存ログレベル上限（例: `warning`, `err`） |
| `--random-delay <duration>` | タイマー発火のランダム遅延（例: `5m`） |
| `--env <KEY=VALUE>` | 環境変数（複数指定可） |
| `--no-notify` | このユニットの失敗通知を無効化 |
| `--dry-run` | ユニットファイルをプレビュー（作成しない） |

## 失敗通知

Slack webhook を設定すると、ユニット失敗時に通知を受け取れます:

```bash
sdtab init --slack-webhook "https://hooks.slack.com/services/T.../B.../xxx"

# ユーザーメンション付き
sdtab init --slack-webhook "https://hooks.slack.com/services/T.../B.../xxx" --slack-mention "U0123456789"
```

テンプレートユニット `sdtab-notify@.service` が作成され、以降追加されるすべてのユニットに `OnFailure=sdtab-notify@%n.service` が設定されます。タイマーやサービスが失敗すると、systemd が通知ユニットを起動し、`curl` で Slack にメッセージを送信します。

Slack の curl テンプレートの代わりに任意のコマンドを失敗時に実行する場合は、絶対パスを指定します（空白・改行・`%`・`$` は不可）:

```bash
sdtab init --on-failure-command /usr/local/bin/notify.sh
```

コマンドには `SDTAB_UNIT=%i`、`SDTAB_HOST=%H`、`SDTAB_MENTION=...` が渡され、`EnvironmentFile` は `-` 付き（任意）になります。webhook なしでコマンドだけ設定しても `OnFailure=` が有効になります。

特定のユニットで通知を無効化するには:

```bash
sdtab add "0 9 * * *" "./quiet-task.sh" --no-notify
```

`Sdtabfile.toml` では `no_notify = true` を使用:

```toml
[timers.quiet-task]
schedule = "0 9 * * *"
command = "./quiet-task.sh"
workdir = "/home/user"
no_notify = true
```

既存のユニットに `OnFailure=sdtab-notify@%n.service` が付いているのに通知設定が無い場合（`slack_webhook` も `on_failure_command` も未設定。設定ファイルが削除された、別ユーザーで `sdtab apply` を実行した、など）、`sdtab apply` は通知を黙って外しません。通知が外れる対象は、`OnFailure=` があり、Sdtabfile の entry で `no_notify = true` が指定されておらず、通知設定が無いユニットです:

- `sdtab apply --dry-run` は従来どおり差分と集計を表示し、加えて stderr に対象ユニット（先頭 10 本、残りは `... and N more`）、理由（`no notification is configured`）、対処方法を警告として出します。
- `--drop-notify` を付けない通常の `sdtab apply` は、ユニットファイルを 1 つも書かず `systemctl` も呼ばずにエラーで終了します。`pending_apply` も変更しません。
- `sdtab apply --drop-notify` はそのまま実行し、対象ユニットから `OnFailure=` を外して、外したユニット数を表示します。

通知を残したい場合は、`sdtab apply` の前に `sdtab init --on-failure-command <path>`（または `sdtab init --slack-webhook <url>`）で通知を設定してください。

## エクスポート形式

`sdtab export` は TOML ファイルを出力します:

```toml
[timers.backup]
schedule = "0 3 * * *"
command = "./backup.sh"
workdir = "/home/user/project"
memory_max = "512M"
rerun = "safe"

[services.web]
command = "node dist/index.js"
workdir = "/home/user/app"
description = "Web Server"
restart = "on-failure"
env_file = "/home/user/.env"
rerun = "never"
```

`rerun = "safe" | "never"` は失敗したユニットの自動再実行可否を表します。sdtab は `# sdtab:rerun=<値>` として保持し export/apply で往復させます。それ以外の値は `sdtab apply` が拒否します（`--dry-run` でも同様）。`rerun` の変更はユニットファイルを再生成しますが、稼働中のサービスは再起動しません。

`sdtab apply Sdtabfile.toml` でファイルからユニットを一括作成できます。`--prune` を付けると sdtab 管理下のユニットでファイルにないものを削除します。

### apply オプション

| オプション | 説明 |
|-----------|------|
| `--prune` | ファイルに無い sdtab 管理下のユニットを削除 |
| `--dry-run` | 適用せずに変更を表示（通知設定が無く `OnFailure=` が外れるユニットがあれば警告） |
| `--drop-notify` | 通知設定が無いときに `OnFailure=` を外すことを許可 |

`# sdtab:command=` メタデータが無いユニットでは、`sdtab export` はグローバル env の PATH で先頭に見つかる同名ファイルが元の絶対パスと一致するときだけ ExecStart をバイナリ名に縮めます（一致しなければ絶対パスのまま）。`sdtab apply` はユニットの `OnFailure=` 行の有無が期待値（通知設定が有効かつ `no_notify` でない）と違う場合も変更としてユニットファイルを書き直します（再起動はせず daemon-reload のみ）。通知設定が無い場合、既存の `OnFailure=` 行を外すには `--drop-notify` が必要です（[失敗通知](#失敗通知)参照）。

## シェル補完

`sdtab completions <shell>` で bash / zsh / fish 用の補完スクリプトを出力します。サブコマンド・フラグに加えて、**管理中のユニット名を動的に補完**します（`sdtab logs <TAB>`、`sdtab edit <TAB>` など）。

追加プログラムは不要で、各シェルの組込み補完機構のみを使います。

### zsh（macOS デフォルト）

```bash
mkdir -p ~/.zsh/completions
sdtab completions zsh > ~/.zsh/completions/_sdtab

# ~/.zshrc に未設定なら追加
cat >> ~/.zshrc <<'EOF'
fpath=(~/.zsh/completions $fpath)
autoload -Uz compinit && compinit
EOF

exec zsh
```

### bash

```bash
sdtab completions bash > ~/.sdtab-completion.bash
echo 'source ~/.sdtab-completion.bash' >> ~/.bashrc
exec bash
```

`bash-completion` パッケージを使っている場合は代わりに以下でも可：

```bash
sdtab completions bash > ~/.local/share/bash-completion/completions/sdtab
```

### fish

```bash
sdtab completions fish > ~/.config/fish/completions/sdtab.fish
```

補完スクリプト内部では `sdtab __names` という隠しサブコマンドを呼んでユニット名を取得します（通常ユーザーが直接叩く必要はありません）。

## 仕組み

sdtab は `~/.config/systemd/user/` に `sdtab-` プレフィックス付きの標準的な systemd ユニットファイルを生成します。独自のデーモンやデータベースは不要で、すべてが素の systemd です。

```
~/.config/systemd/user/
├── sdtab-backup.service    # [Service] 定義
├── sdtab-backup.timer      # [Timer] OnCalendar 付き
├── sdtab-web.service       # 常駐サービス
├── sdtab-notify@.service   # 失敗通知テンプレート（webhook 設定時）
```

メタデータはサービスファイル内のコメント（`# sdtab:type=`, `# sdtab:cron=` など）として保存されるため、外部データベースなしで元の設定を復元できます。

## 他ツールとの比較

| | sdtab | crontab | [systemd-cron](https://github.com/systemd-cron/systemd-cron) | [fcron](http://fcron.free.fr/) | [jobber](https://github.com/dshearer/jobber) |
|---|---|---|---|---|---|
| コマンド1つでタイマー作成 | Yes | Yes | No（crontab ファイル経由） | Yes | Yes |
| 常駐サービス対応 | Yes（`@service`） | No | No（oneshot のみ） | No | No |
| リソース制限（メモリ/CPU） | `--memory-max`, `--cpu-quota` | No | 手動（ユニットファイル編集） | No | No |
| 設定エクスポート/インポート | Yes（TOML） | `crontab -l`（テキスト） | No | No | No |
| 機械可読出力 | `--json` | No | No | No | No |
| バックエンド | systemd ネイティブ | crond | systemd（自動生成） | 独自デーモン | 独自デーモン |
| root 不要のユーザー実行 | Yes | Yes | システムレベル | root 必要 | root 必要 |

## テスト

cron パーサー、ユニットファイル生成、TOML シリアライズは 146 個のユニットテストでカバーされています:

```bash
cargo test
```

## AI エージェント対応

`sdtab init` は [Claude Code](https://docs.anthropic.com/en/docs/claude-code) のスキルファイルを `~/.claude/commands/sdtab.md` にインストールします。以降、どのプロジェクトからでも自然言語で systemd タイマーを管理できます:

```
You> /sdtab 毎朝9時にreport.pyを実行して
```

Claude Code が意図を解釈し、`sdtab add "0 9 * * *" "uv run ./report.py" --dry-run` で確認を求めた後、タイマーを作成します。

スキルは**グローバルに動作**します。sdtab リポジトリの中だけでなく、インストール後はどのプロジェクトの Claude Code セッションからでも `/sdtab` でタイマーやサービスの作成・管理が可能です。

その他:

- **`CLAUDE.md`** — AI エージェントが自動で読み込むプロジェクト指示書
- **`--dry-run`** — 実行前にユニットファイルをプレビュー
- **`--json`** — プログラムから扱いやすい機械可読出力

```bash
sdtab list --json
```

```json
[
  {"name":"backup","type":"timer","schedule":"0 3 * * *","command":"./backup.sh","status":"Mon 2026-03-02 03:00:00 JST"},
  {"name":"web","type":"service","schedule":"@service","command":"node index.js","status":"active"}
]
```

## ライセンス

MIT
