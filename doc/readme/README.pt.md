# dcue

[English](../../README.md) | [简体中文](README.zh-CN.md) | [हिन्दी](README.hi.md) | [Español](README.es.md) | [العربية](README.ar.md) | [Français](README.fr.md) | **Português** | [Bahasa Indonesia](README.id.md) | [Русский](README.ru.md) | [Deutsch](README.de.md) | [日本語](README.ja.md) | [Tiếng Việt](README.vi.md) | [한국어](README.ko.md)

**Data / Directory / Discipline CUE em um único binário Rust puro de ~2 MiB.** Árvore de projetos nativa, catálogo local `<10ms` e topologia web interativa.

![Demo dcue](../../doc/assets/dcue-demo.gif)

## Começar

Baixe `dcue-linux-x86_64` ou `dcue-windows-x86_64.exe` em [Releases](https://github.com/abysslover/dcue/releases) e execute:

```sh
install -m 0755 dcue-linux-x86_64 ~/.local/bin/dcue
dcue setup --code-root ~/projects --attach-lico --apply
dcue
```

Execute `dcue` para abrir a janela desktop nativa destacada (sem expor porta), `dcue -h` para comandos CLI ou `dcue --web` para o painel HTTP no navegador.

## Visualize sua árvore de projetos e camadas de armazenamento

Expanda domínios, categorias e diretórios reais sob demanda sem limite de profundidade, com barras Hot/Warm, filtros de 10 tipos e proteção `LOCK` apenas de metadados para pastas restritas.

![GUI nativa dcue](../../doc/assets/dcue-gui.png)

## Explore relações no navegador ou no Lico

Execute `dcue --web` para inspecionar conexões SVG interativas entre repositórios de código, workspaces Hot/Warm, repos de referência e componentes 3-split, ou consuma `dcue tree --json` no [Lico](https://github.com/abysslover/lico).

![Visualização web dcue](../../doc/assets/dcue-web.png)

## Use no terminal ou em scripts

```sh
dcue find my-project   # Busca local em <10ms
dcue tree --json       # Snapshot JSON de árvore / armazenamento / topologia
dcue doctor            # Verifica raízes, manifestos e symlinks
dcue gc                # Limpeza segura de caches (dry-run por padrão)
dcue repo list         # Índice central de repositórios de referência
dcue comp check .      # Regras de componentes 3-split e recibos SHA-256
```

## Mais

| Quero | Ler |
|---|---|
| configurar domínios, raízes e policy.toml | [Guia / Configuração](../../doc/guide.md#configuration) |
| ver todos os comandos e atalhos | [Guia / Comandos](../../doc/guide.md#commands-and-shortcuts) |
| conectar o dcue ao Lico | [Guia / Integração Lico](../../doc/guide.md#lico-integration) |
| compilar a partir do código-fonte | [Guia / Build](../../doc/guide.md#build-from-source) |
| apoiar o projeto | [GitHub Sponsors](https://github.com/sponsors/abysslover) |

Binário único 100% Rust puro sem crates externos de GUI ou HTTP.

[MIT](../../LICENSE).
