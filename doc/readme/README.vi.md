# dcue

[English](../../README.md) | [简体中文](README.zh-CN.md) | [हिन्दी](README.hi.md) | [Español](README.es.md) | [العربية](README.ar.md) | [Français](README.fr.md) | [Português](README.pt.md) | [Bahasa Indonesia](README.id.md) | [Русский](README.ru.md) | [Deutsch](README.de.md) | [日本語](README.ja.md) | **Tiếng Việt** | [한국어](README.ko.md)

**Data / Directory / Discipline CUE trong một tệp thực thi Rust thuần ~2 MiB.** Cây dự án native, danh mục cục bộ `<10ms` và sơ đồ quan hệ web tương tác.

![Demo dcue](../../doc/assets/dcue-demo.gif)

## Bắt đầu

Tải `dcue-linux-x86_64` hoặc `dcue-windows-x86_64.exe` từ [Releases](https://github.com/abysslover/dcue/releases), sau đó chạy:

```sh
install -m 0755 dcue-linux-x86_64 ~/.local/bin/dcue
dcue setup --code-root ~/projects --attach-lico --apply
dcue
```

Chạy `dcue` để mở cửa sổ desktop native tách biệt (không mở cổng), `dcue -h` để xem lệnh CLI, hoặc `dcue --web` để mở giao diện trình duyệt HTTP.

## Trực quan hóa cây dự án và tầng lưu trữ

Mở rộng domain, danh mục và thư mục thực tế theo kiểu tải lười không giới hạn độ sâu, cùng thanh dung lượng Hot/Warm, bộ lọc 10 loại và khóa `LOCK` chỉ đọc siêu dữ liệu cho thư mục hạn chế.

![GUI native dcue](../../doc/assets/dcue-gui.png)

## Khám phá liên kết trên trình duyệt hoặc Lico

Chạy `dcue --web` để xem đồ thị SVG giữa mã nguồn, workspace Hot/Warm, repo tham chiếu và component 3-split, hoặc kết nối `dcue tree --json` với [Lico](https://github.com/abysslover/lico).

![Giao diện web dcue](../../doc/assets/dcue-web.png)

## Dùng từ terminal hoặc script

```sh
dcue find my-project   # Tìm kiếm cục bộ <10ms
dcue tree --json       # Ảnh chụp JSON cây / lưu trữ / sơ đồ quan hệ
dcue doctor            # Kiểm tra gốc quản lý, manifest và symlink
dcue gc                # Dọn cache an toàn (mặc định dry-run)
dcue repo list         # Danh mục repo tham chiếu tập trung
dcue comp check .      # Kiểm tra component 3-split và biên nhận SHA-256
```

## Xem thêm

| Tôi muốn | Đọc |
|---|---|
| cấu hình domain, root và policy.toml | [Hướng dẫn / Cấu hình](../../doc/guide.md#configuration) |
| xem mọi lệnh CLI và phím tắt | [Hướng dẫn / Lệnh](../../doc/guide.md#commands-and-shortcuts) |
| tích hợp dcue với Lico | [Hướng dẫn / Tích hợp Lico](../../doc/guide.md#lico-integration) |
| biên dịch từ mã nguồn | [Hướng dẫn / Biên dịch](../../doc/guide.md#build-from-source) |
| ủng hộ dự án | [GitHub Sponsors](https://github.com/sponsors/abysslover) |

100% Rust thuần không dùng crate GUI hay HTTP bên ngoài.

[MIT](../../LICENSE).
