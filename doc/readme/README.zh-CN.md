# dcue

[English](../../README.md) | **简体中文** | [हिन्दी](README.hi.md) | [Español](README.es.md) | [العربية](README.ar.md) | [Français](README.fr.md) | [Português](README.pt.md) | [Bahasa Indonesia](README.id.md) | [Русский](README.ru.md) | [Deutsch](README.de.md) | [日本語](README.ja.md) | [Tiếng Việt](README.vi.md) | [한국어](README.ko.md)

**将 Data / Directory / Discipline CUE 装进约 2 MiB 的纯 Rust 单文件二进制。** 原生桌面项目树、`<10ms` 本地目录索引与交互式 Web 拓扑图一步到位。

![dcue 演示](../../doc/assets/dcue-demo.gif)

## 快速开始

从 [Releases](https://github.com/abysslover/dcue/releases) 下载 `dcue-linux-x86_64` 或 `dcue-windows-x86_64.exe` 后运行:

```sh
install -m 0755 dcue-linux-x86_64 ~/.local/bin/dcue
dcue setup --code-root ~/projects --attach-lico --apply
dcue
```

运行 `dcue` 打开独立原生窗口（不暴露端口），`dcue -h` 查看 CLI 命令，`dcue --web` 启动 HTTP 浏览器视图。

## 可视化项目树与存储层级

支持无深度限制的按需懒加载展开域、分类与真实项目目录，内置 Hot/Warm 存储容量条、10 类筛选标签及受限目录 `LOCK`（仅元数据）保护。

![dcue 原生桌面 GUI](../../doc/assets/dcue-gui.png)

## 在浏览器或 Lico 中探索关系拓扑

通过 `dcue --web` 查看代码仓库、Hot/Warm 工作区、集中参考仓库与三段式组件的交互式 SVG 拓扑，也可通过 `dcue tree --json` 直接接入 [Lico](https://github.com/abysslover/lico)。

![dcue Web 可视化](../../doc/assets/dcue-web.png)

## 在终端或脚本中使用

```sh
dcue find my-project   # <10ms 目录检索（替代递归 find）
dcue tree --json       # 结构化项目树 / 存储 / 拓扑 JSON 快照
dcue doctor            # 校验受管根目录、清单与符号链接
dcue gc                # 安全清理可重建缓存（默认 dry-run）
dcue repo list         # 查看集中式外部参考仓库索引
dcue comp check .      # 三段式组件规范检查与 SHA-256 信任凭据
```

## 更多文档

| 需求 | 链接 |
|---|---|
| 配置域、根目录与 policy.toml | [指南 / 配置](../../doc/guide.md#configuration) |
| 查看全部 CLI 命令与快捷键 | [指南 / 命令与快捷键](../../doc/guide.md#commands-and-shortcuts) |
| 与 Lico 集成 (`catalog.json` / `--web`) | [指南 / Lico 集成](../../doc/guide.md#lico-integration) |
| 从源码构建并验证校验和 | [指南 / 构建](../../doc/guide.md#build-from-source) |
| 赞助本项目 | [GitHub Sponsors](https://github.com/sponsors/abysslover) |

100% 纯 Rust 单文件二进制，零外部 GUI/HTTP crate 依赖。

[MIT](../../LICENSE).
