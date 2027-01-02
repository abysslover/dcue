# dcue

**English** | [简体中文](doc/readme/README.zh-CN.md) | [हिन्दी](doc/readme/README.hi.md) | [Español](doc/readme/README.es.md) | [العربية](doc/readme/README.ar.md) | [Français](doc/readme/README.fr.md) | [Português](doc/readme/README.pt.md) | [Bahasa Indonesia](doc/readme/README.id.md) | [Русский](doc/readme/README.ru.md) | [Deutsch](doc/readme/README.de.md) | [日本語](doc/readme/README.ja.md) | [Tiếng Việt](doc/readme/README.vi.md) | [한국어](doc/readme/README.ko.md)

**Data / Directory / Discipline CUE in one ~2 MiB pure-Rust binary.** Native desktop project tree, `<10ms` local catalog, and interactive web topology for agentic workspaces.

![dcue demo](doc/assets/dcue-demo.gif)

## Start

Get `dcue-linux-x86_64` or `dcue-windows-x86_64.exe` from [Releases](https://github.com/abysslover/dcue/releases), then:

```sh
install -m 0755 dcue-linux-x86_64 ~/.local/bin/dcue
dcue setup --code-root ~/projects --attach-lico --apply
dcue
```

Run `dcue` for the detached native desktop window (no port exposed), `dcue -h` for CLI commands, or `dcue --web` for the HTTP browser view.

## Visualize your project tree and storage tiers

Expand domains, categories, and live project directories lazily on demand with zero depth limits, Hot/Warm capacity bars, 10-kind filters, and metadata-only `LOCK` protection for restricted directories.

![dcue native desktop GUI](doc/assets/dcue-gui.png)

## Explore relationships in your browser or Lico

Run `dcue --web` to inspect interactive SVG Bezier links connecting code repos, Hot/Warm workspaces, centralized reference repos, and 3-split components, or consume `dcue tree --json` directly from [Lico](https://github.com/abysslover/lico).

![dcue web visualization](doc/assets/dcue-web.png)

## Use it from a terminal or script

```sh
dcue find my-project       # <10ms catalog search (replaces recursive find)
dcue index build --apply   # Build compact BM25 + quantized vector index (DCUI)
dcue search "avatar fp8"   # Hybrid fulltext + vector RRF search across SW assets
dcue third-party scan      # Discover/classify/audit third_party concepts & repos
dcue broker path --json    # Canonical catalog/index/socket/named-pipe contract
dcue tree --json           # Structured project tree + storage + topology
```

## More

| I want to | Read |
|---|---|
| configure domains, roots, and policy.toml | [Guide / Configuration](doc/guide.md#configuration) |
| see every CLI command and GUI shortcut | [Guide / Commands & Shortcuts](doc/guide.md#commands-and-shortcuts) |
| connect dcue to Lico (`--embed` / `broker` / `--web`) | [Guide / Lico Integration](doc/guide.md#lico-integration) |
| view the HW/SW architecture roadmap | [Roadmap](doc/roadmap.md) |
| build from source and verify checksums | [Guide / Build](doc/guide.md#build-from-source) |
| support the project | [GitHub Sponsors](https://github.com/sponsors/abysslover) |

100% pure Rust single binary with zero external GUI or HTTP crates (dynamic X11 + Pango/Cairo UTF-8 on Linux, embedded loopback HTTP server for `--web`).

[MIT](LICENSE).
