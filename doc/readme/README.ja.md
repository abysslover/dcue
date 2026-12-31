# dcue

[English](../../README.md) | [简体中文](README.zh-CN.md) | [हिन्दी](README.hi.md) | [Español](README.es.md) | [العربية](README.ar.md) | [Français](README.fr.md) | [Português](README.pt.md) | [Bahasa Indonesia](README.id.md) | [Русский](README.ru.md) | [Deutsch](README.de.md) | **日本語** | [Tiếng Việt](README.vi.md) | [한국어](README.ko.md)

**Data / Directory / Discipline CUE を ~2 MiB の純粋 Rust 単一バイナリで。** ネイティブプロジェクトツリー、`<10ms` ローカルカタログ、対話型 Web トポロジーを提供します。

![dcue デモ](../../doc/assets/dcue-demo.gif)

## クイックスタート

[Releases](https://github.com/abysslover/dcue/releases) から `dcue-linux-x86_64` または `dcue-windows-x86_64.exe` を取得して実行します:

```sh
install -m 0755 dcue-linux-x86_64 ~/.local/bin/dcue
dcue setup --code-root ~/projects --attach-lico --apply
dcue
```

`dcue` でネイティブウィンドウを起動（ポート非公開）、`dcue -h` で CLI ヘルプ、`dcue --web` でブラウザ UI を起動します。

## プロジェクトツリーとストレージ階層を可視化

深さ制限のない遅延読み込みでドメイン・カテゴリ・実ディレクトリをオンデマンド展開し、Hot/Warm 使用率バー、10 種フィルタ、制限ディレクトリの `LOCK`（メタデータ専用）保護を一目で確認できます。

![dcue ネイティブ GUI](../../doc/assets/dcue-gui.png)

## ブラウザや Lico で依存トポロジーを探索

`dcue --web` でコードリポジトリ、Hot/Warm ワークスペース、参照リポジトリ、3 分割コンポーネントの SVG トポロジーを確認でき、[Lico](https://github.com/abysslover/lico) とも `dcue tree --json` で連携できます。

![dcue Web 可視化](../../doc/assets/dcue-web.png)

## ターミナルやスクリプトから利用

```sh
dcue find my-project   # <10ms カタログ検索
dcue tree --json       # ツリー / ストレージ / トポロジー JSON スナップショット
dcue doctor            # ルート・マニフェスト・シンボリックリンク診断
dcue gc                # 安全なキャッシュ GC（既定は dry-run）
dcue repo list         # 中央参照リポジトリ一覧
dcue comp check .      # 3 分割コンポーネント検査と SHA-256 検証
```

## 詳細情報

| 目的 | リンク |
|---|---|
| ドメイン・ルート・policy.toml の設定 | [ガイド / 設定](../../doc/guide.md#configuration) |
| 全 CLI コマンドとショートカット | [ガイド / コマンド](../../doc/guide.md#commands-and-shortcuts) |
| Lico 連携 (`catalog.json` / `--web`) | [ガイド / Lico 連携](../../doc/guide.md#lico-integration) |
| ソースからのビルド | [ガイド / ビルド](../../doc/guide.md#build-from-source) |
| プロジェクトを支援 | [GitHub Sponsors](https://github.com/sponsors/abysslover) |

外部 GUI/HTTP クレート不要の 100% 純粋 Rust 単一バイナリです。

[MIT](../../LICENSE).
