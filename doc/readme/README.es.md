# dcue

[English](../../README.md) | [简体中文](README.zh-CN.md) | [हिन्दी](README.hi.md) | **Español** | [العربية](README.ar.md) | [Français](README.fr.md) | [Português](README.pt.md) | [Bahasa Indonesia](README.id.md) | [Русский](README.ru.md) | [Deutsch](README.de.md) | [日本語](README.ja.md) | [Tiếng Việt](README.vi.md) | [한국어](README.ko.md)

**Data / Directory / Discipline CUE en un único binario Rust puro de ~2 MiB.** Árbol de proyectos nativo, catálogo local en `<10ms` y topología web interactiva.

![dcue demo](../../doc/assets/dcue-demo.gif)

## Inicio rápido

Descarga `dcue-linux-x86_64` o `dcue-windows-x86_64.exe` desde [Releases](https://github.com/abysslover/dcue/releases) y ejecuta:

```sh
install -m 0755 dcue-linux-x86_64 ~/.local/bin/dcue
dcue setup --code-root ~/projects --attach-lico --apply
dcue
```

Ejecuta `dcue` para abrir la ventana nativa desacoplada (sin exponer puerto), `dcue -h` para ver comandos CLI o `dcue --web` para la vista en navegador.

## Visualiza tu árbol de proyectos y niveles de almacenamiento

Expande dominios, categorías y directorios reales bajo demanda sin límite de profundidad, con barras Hot/Warm, filtros de 10 tipos y protección `LOCK` de solo metadatos para zonas restringidas.

![dcue GUI nativa](../../doc/assets/dcue-gui.png)

## Explora relaciones en tu navegador o en Lico

Ejecuta `dcue --web` para inspeccionar enlaces SVG interactivos entre repositorios de código, espacios Hot/Warm, repos de referencia y componentes, o integra `dcue tree --json` con [Lico](https://github.com/abysslover/lico).

![dcue visualización web](../../doc/assets/dcue-web.png)

## Úsalo desde terminal o scripts

```sh
dcue find my-project   # Búsqueda local en <10ms
dcue tree --json       # Instantánea JSON del árbol, almacenamiento y topología
dcue doctor            # Verifica raíces, manifiestos y enlaces simbólicos
dcue gc                # Limpieza segura de cachés (dry-run por defecto)
dcue repo list         # Índice centralizado de repositorios de referencia
dcue comp check .      # Reglas de componentes 3-split y recibos SHA-256
```

## Más

| Quiero | Leer |
|---|---|
| configurar dominios, raíces y policy.toml | [Guía / Configuración](../../doc/guide.md#configuration) |
| ver todos los comandos y atajos | [Guía / Comandos](../../doc/guide.md#commands-and-shortcuts) |
| conectar dcue con Lico | [Guía / Integración Lico](../../doc/guide.md#lico-integration) |
| compilar desde el código fuente | [Guía / Compilación](../../doc/guide.md#build-from-source) |
| apoyar el proyecto | [GitHub Sponsors](https://github.com/sponsors/abysslover) |

Binario único 100% Rust puro sin crates externos de GUI ni HTTP.

[MIT](../../LICENSE).
