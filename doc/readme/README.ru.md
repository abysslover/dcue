# dcue

[English](../../README.md) | [简体中文](README.zh-CN.md) | [हिन्दी](README.hi.md) | [Español](README.es.md) | [العربية](README.ar.md) | [Français](README.fr.md) | [Português](README.pt.md) | [Bahasa Indonesia](README.id.md) | **Русский** | [Deutsch](README.de.md) | [日本語](README.ja.md) | [Tiếng Việt](README.vi.md) | [한국어](README.ko.md)

**Data / Directory / Discipline CUE в одном бинарнике на чистом Rust (~2 MiB).** Нативное дерево проектов, локальный каталог `<10ms` и интерактивная веб-топология.

![Демо dcue](../../doc/assets/dcue-demo.gif)

## Быстрый старт

Скачайте `dcue-linux-x86_64` или `dcue-windows-x86_64.exe` из [Releases](https://github.com/abysslover/dcue/releases) и запустите:

```sh
install -m 0755 dcue-linux-x86_64 ~/.local/bin/dcue
dcue setup --code-root ~/projects --attach-lico --apply
dcue
```

Запустите `dcue` для нативного окна (без открытия порта), `dcue -h` для справки CLI или `dcue --web` для браузерного интерфейса.

## Визуализация дерева проектов и уровней хранения

Ленивое раскрытие доменов, категорий и реальных каталогов без ограничения глубины, шкалы Hot/Warm, фильтры по 10 типам и защита `LOCK` (только метаданные) для ограниченных каталогов.

![Нативный GUI dcue](../../doc/assets/dcue-gui.png)

## Изучайте связи в браузере или Lico

Запустите `dcue --web` для интерактивной SVG-топологии между кодом, рабочими областями Hot/Warm, справочными репо и 3-split компонентами, или передавайте `dcue tree --json` в [Lico](https://github.com/abysslover/lico).

![Веб-визуализация dcue](../../doc/assets/dcue-web.png)

## Использование в терминале и скриптах

```sh
dcue find my-project   # Локальный поиск за <10ms
dcue tree --json       # JSON-снимок дерева / дисков / топологии
dcue doctor            # Проверка корней, манифестов и симлинков
dcue gc                # Безопасная очистка кэшей (по умолчанию dry-run)
dcue repo list         # Индекс централизованных справочных репозиториев
dcue comp check .      # Проверки 3-split компонентов и SHA-256 квитанции
```

## Подробнее

| Мне нужно | Читать |
|---|---|
| настроить домены, корни и policy.toml | [Руководство / Настройка](../../doc/guide.md#configuration) |
| посмотреть все команды и клавиши | [Руководство / Команды](../../doc/guide.md#commands-and-shortcuts) |
| подключить dcue к Lico | [Руководство / Lico](../../doc/guide.md#lico-integration) |
| собрать из исходников | [Руководство / Сборка](../../doc/guide.md#build-from-source) |
| поддержать проект | [GitHub Sponsors](https://github.com/sponsors/abysslover) |

100% чистый Rust без внешних GUI и HTTP крейтов.

[MIT](../../LICENSE).
