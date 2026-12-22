# HyperExplorer

[![CI](https://github.com/achillenr/hyper-explorer/actions/workflows/ci.yml/badge.svg)](https://github.com/achillenr/hyper-explorer/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)

Explorateur de fichiers Windows natif écrit en Rust (`egui` / `eframe`), conçu pour indexer un disque complet et rechercher des fichiers en quelques millisecondes.

## Fonctionnalités

- **Indexation NTFS directe** : lecture de la Master File Table (MFT) et suivi incrémental en temps réel via l'USN Journal (avec repli automatique sur `jwalk` sans droits administrateur).
- **Index compact en mémoire** : stockage *Structure-of-Arrays* (SoA) et arène de chaînes contiguë pour maintenir une faible empreinte mémoire et des recherches rapides sur plus d'un million d'entrées.
- **Recherche avancée** : matching fuzzy parallèle (`nucleo-matcher` + `rayon`), expressions régulières (`/regex/`), et filtres structurés (`ext:`, `size:>10mb`, `dm:today`, etc.).
- **Recherche full-text** : moteur de recherche dans le contenu des fichiers multi-thread et annulable basé sur `grep-searcher` (cœur de `ripgrep`).
- **Interface GPU virtualisée** : onglets (`Ctrl+T`, `Ctrl+W`), recherche instantanée (`Ctrl+F`), aperçu texte/image intégré et intégration au Shell Windows (`SHFileOperationW`, `ShellExecuteW`).

## Architecture

```text
hyper-explorer/
├── assets/                   # Icône Windows de l'application
├── crates/
│   ├── indexer-core/         # Arène SoA, lecture MFT/USN, parseur de requêtes, fallback jwalk
│   ├── content-search/       # Recherche full-text parallèle annulable (grep-searcher)
│   ├── ntfs-service/         # Service Windows privilégié diffusant l'index via Named Pipe
│   └── explorer-app/         # Interface desktop egui/eframe et client IPC
├── Cargo.toml
└── Makefile
```

En mode NTFS temps réel, `ntfs-service` tourne avec des privilèges élevés et expose les snapshots et deltas USN sur le tube nommé `\\.\pipe\hyper_explorer_idx`, consommé par `explorer-app` sans exécuter l'interface graphique en administrateur.

## Prérequis

- Windows 10 ou Windows 11 (x86-64)
- Toolchain Rust (édition 2021+, `cargo` et MSVC / Windows SDK)

## Commandes

| Action | Via `Makefile` | Commande directe |
| :--- | :--- | :--- |
| Afficher l'aide | `make help` | — |
| Lancer l'application (mode standard) | `make run` | `cargo run --release -p explorer-app` |
| Lancer le service NTFS MFT *(Admin)* | `make service` | `cargo run --release -p ntfs-service -- --console` |
| Compiler tout le workspace (release) | `make build` | `cargo build --release --workspace` |
| Exécuter tests + benchmark 1M | `make test` | `cargo test --workspace` |
| Vérification statique | `make check` | `cargo check --workspace --all-targets` |
| Lint (`clippy`) | `make lint` | `cargo clippy --workspace --all-targets` |
| Vérifier le formatage | `make fmt` | `cargo fmt --all -- --check` |
| Nettoyer `target/` | `make clean` | `cargo clean` |

## Licence

Distribué sous licence [MIT](LICENSE).
