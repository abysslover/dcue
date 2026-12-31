# dcue

[English](../../README.md) | [简体中文](README.zh-CN.md) | [हिन्दी](README.hi.md) | [Español](README.es.md) | [العربية](README.ar.md) | **Français** | [Português](README.pt.md) | [Bahasa Indonesia](README.id.md) | [Русский](README.ru.md) | [Deutsch](README.de.md) | [日本語](README.ja.md) | [Tiếng Việt](README.vi.md) | [한국어](README.ko.md)

**Data / Directory / Discipline CUE dans un seul binaire Rust pur de ~2 MiB.** Arborescence native des projets, catalogue local `<10ms` et topologie web interactive.

![dcue démo](../../doc/assets/dcue-demo.gif)

## Démarrage

Téléchargez `dcue-linux-x86_64` ou `dcue-windows-x86_64.exe` depuis [Releases](https://github.com/abysslover/dcue/releases), puis :

```sh
install -m 0755 dcue-linux-x86_64 ~/.local/bin/dcue
dcue setup --code-root ~/projects --attach-lico --apply
dcue
```

Lancez `dcue` pour ouvrir la fenêtre native détachée (sans exposer de port), `dcue -h` pour la CLI ou `dcue --web` pour le tableau de bord navigateur.

## Visualisez votre arborescence et vos niveaux de stockage

Dépliez domaines, catégories et répertoires à la demande sans limite de profondeur, avec barres Hot/Warm, filtres par 10 catégories et verrou `LOCK` en métadonnées seules pour les zones restreintes.

![dcue GUI native](../../doc/assets/dcue-gui.png)

## Explorez les relations dans le navigateur ou Lico

Lancez `dcue --web` pour visualiser en SVG les liens entre dépôts de code, espaces Hot/Warm, dépôts de référence et composants, ou utilisez `dcue tree --json` avec [Lico](https://github.com/abysslover/lico).

![dcue interface web](../../doc/assets/dcue-web.png)

## Depuis un terminal ou un script

```sh
dcue find my-project   # Recherche locale en <10ms
dcue tree --json       # Instantané JSON arbre / stockage / topologie
dcue doctor            # Vérification des racines, manifestes et liens
dcue gc                # Nettoyage sûr des caches (dry-run par défaut)
dcue repo list         # Index centralisé des dépôts de référence
dcue comp check .      # Contrôle des composants 3-split et reçus SHA-256
```

## Plus

| Je veux | Lire |
|---|---|
| configurer domaines, racines et policy.toml | [Guide / Configuration](../../doc/guide.md#configuration) |
| voir toutes les commandes et raccourcis | [Guide / Commandes](../../doc/guide.md#commands-and-shortcuts) |
| connecter dcue à Lico | [Guide / Intégration Lico](../../doc/guide.md#lico-integration) |
| compiler depuis les sources | [Guide / Compilation](../../doc/guide.md#build-from-source) |
| soutenir le projet | [GitHub Sponsors](https://github.com/sponsors/abysslover) |

Binaire unique 100% Rust pur sans crate GUI ni HTTP externe.

[MIT](../../LICENSE).
