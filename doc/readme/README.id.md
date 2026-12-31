# dcue

[English](../../README.md) | [简体中文](README.zh-CN.md) | [हिन्दी](README.hi.md) | [Español](README.es.md) | [العربية](README.ar.md) | [Français](README.fr.md) | [Português](README.pt.md) | **Bahasa Indonesia** | [Русский](README.ru.md) | [Deutsch](README.de.md) | [日本語](README.ja.md) | [Tiếng Việt](README.vi.md) | [한국어](README.ko.md)

**Data / Directory / Discipline CUE dalam satu biner Rust murni ~2 MiB.** Pohon proyek desktop native, katalog lokal `<10ms`, dan topologi web interaktif.

![Demo dcue](../../doc/assets/dcue-demo.gif)

## Mulai

Unduh `dcue-linux-x86_64` atau `dcue-windows-x86_64.exe` dari [Releases](https://github.com/abysslover/dcue/releases), lalu jalankan:

```sh
install -m 0755 dcue-linux-x86_64 ~/.local/bin/dcue
dcue setup --code-root ~/projects --attach-lico --apply
dcue
```

Jalankan `dcue` untuk membuka jendela desktop native terpisah (tanpa membuka port), `dcue -h` untuk perintah CLI, atau `dcue --web` untuk tampilan browser HTTP.

## Visualisasi pohon proyek dan tier penyimpanan

Buka domain, kategori, dan direktori proyek secara lazy-loading tanpa batas kedalaman, lengkap dengan bilah kapasitas Hot/Warm, filter 10 jenis, dan kunci `LOCK` khusus metadata untuk folder terbatas.

![GUI desktop native dcue](../../doc/assets/dcue-gui.png)

## Jelajahi relasi di browser atau Lico

Jalankan `dcue --web` untuk memeriksa tautan SVG interaktif antara repositori kode, workspace Hot/Warm, repo referensi, dan komponen 3-split, atau gunakan `dcue tree --json` di [Lico](https://github.com/abysslover/lico).

![Visualisasi web dcue](../../doc/assets/dcue-web.png)

## Gunakan dari terminal atau skrip

```sh
dcue find my-project   # Pencarian katalog <10ms
dcue tree --json       # Snapshot JSON pohon / penyimpanan / topologi
dcue doctor            # Periksa root, manifest, dan symlink
dcue gc                # Pembersihan cache aman (default dry-run)
dcue repo list         # Indeks repo referensi terpusat
dcue comp check .      # Pemeriksaan komponen 3-split & bukti SHA-256
```

## Selengkapnya

| Saya ingin | Baca |
|---|---|
| mengatur domain, root, dan policy.toml | [Panduan / Konfigurasi](../../doc/guide.md#configuration) |
| melihat semua perintah dan pintasan | [Panduan / Perintah](../../doc/guide.md#commands-and-shortcuts) |
| menghubungkan dcue dengan Lico | [Panduan / Integrasi Lico](../../doc/guide.md#lico-integration) |
| build dari kode sumber | [Panduan / Build](../../doc/guide.md#build-from-source) |
| mendukung proyek ini | [GitHub Sponsors](https://github.com/sponsors/abysslover) |

100% biner tunggal Rust murni tanpa crate GUI atau HTTP eksternal.

[MIT](../../LICENSE).
