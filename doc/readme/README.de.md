# dcue

[English](../../README.md) | [简体中文](README.zh-CN.md) | [हिन्दी](README.hi.md) | [Español](README.es.md) | [العربية](README.ar.md) | [Français](README.fr.md) | [Português](README.pt.md) | [Bahasa Indonesia](README.id.md) | [Русский](README.ru.md) | **Deutsch** | [日本語](README.ja.md) | [Tiếng Việt](README.vi.md) | [한국어](README.ko.md)

**Data / Directory / Discipline CUE in einer ~2 MiB Pure-Rust-Binary.** Nativer Projektbaum, `<10ms`-Lokalkatalog und interaktive Web-Topologie für Workspaces.

![dcue Demo](../../doc/assets/dcue-demo.gif)

## Schnellstart

Lade `dcue-linux-x86_64` oder `dcue-windows-x86_64.exe` von [Releases](https://github.com/abysslover/dcue/releases) herunter und starte:

```sh
install -m 0755 dcue-linux-x86_64 ~/.local/bin/dcue
dcue setup --code-root ~/projects --attach-lico --apply
dcue
```

Starte `dcue` für das native Desktop-Fenster (ohne offenen Port), `dcue -h` für CLI-Befehle oder `dcue --web` für die Browser-Ansicht.

## Projektbaum und Speicherstufen visualisieren

Klappe Domänen, Kategorien und echte Verzeichnisse per Lazy-Loading ohne Tiefenbegrenzung auf — mit Hot/Warm-Auslastungsbalken, 10-Typ-Filtern und `LOCK`-Metadaten-Schutz für geschützte Bereiche.

![dcue native Desktop-GUI](../../doc/assets/dcue-gui.png)

## Beziehungen im Browser oder in Lico erkunden

Mit `dcue --web` siehst du interaktive SVG-Verbindungen zwischen Code-Repos, Hot/Warm-Workspaces, Referenz-Repos und 3-Split-Komponenten oder bindest `dcue tree --json` in [Lico](https://github.com/abysslover/lico) ein.

![dcue Web-Visualisierung](../../doc/assets/dcue-web.png)

## Im Terminal oder in Skripten nutzen

```sh
dcue find my-project   # <10ms-Katalogsuche
dcue tree --json       # Strukturierter Baum / Speicher / Topologie als JSON
dcue doctor            # Prüfung von Roots, Manifesten und Symlinks
dcue gc                # Sichere Cache-Bereinigung (Standard: dry-run)
dcue repo list         # Zentraler Referenz-Repo-Index
dcue comp check .      # 3-Split-Komponentenregeln & SHA-256-Nachweise
```

## Mehr

| Ich möchte | Lesen |
|---|---|
| Domänen, Roots und policy.toml konfigurieren | [Leitfaden / Konfiguration](../../doc/guide.md#configuration) |
| alle Befehle und Tastenkürzel sehen | [Leitfaden / Befehle](../../doc/guide.md#commands-and-shortcuts) |
| dcue mit Lico verbinden | [Leitfaden / Lico-Integration](../../doc/guide.md#lico-integration) |
| selbst aus dem Quellcode bauen | [Leitfaden / Build](../../doc/guide.md#build-from-source) |
| das Projekt unterstützen | [GitHub Sponsors](https://github.com/sponsors/abysslover) |

100% Pure Rust ohne externe GUI- oder HTTP-Crates.

[MIT](../../LICENSE).
