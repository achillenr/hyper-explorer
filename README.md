# HyperExplorer

Explorateur de fichiers Windows natif écrit en Rust (`egui` / `eframe`), conçu pour indexer un disque complet et rechercher des fichiers en quelques millisecondes.

## Fonctionnalités

- **Indexation NTFS directe** : lecture de la Master File Table (MFT) et suivi incrémental en temps réel via l'USN Journal (avec repli automatique sur `jwalk` sans droits administrateur).
- **Index compact en mémoire** : stockage *Structure-of-Arrays* (SoA) et arène de chaînes contiguë pour maintenir une faible empreinte mémoire et des recherches rapides sur plus d'un million d'entrées.
- **Recherche avancée** : matching fuzzy parallèle (`nucleo-matcher` + `rayon`), expressions régulières (`/regex/`), et filtres structurés (`ext:`, `size:>10mb`, `dm:today`, etc.).
- **Recherche full-text** : moteur de recherche dans le contenu des fichiers multi-thread et annulable basé sur `grep-searcher` (cœur de `ripgrep`).
- **Interface GPU virtualisée** : onglets (`Ctrl+T`, `Ctrl+W`), recherche instantanée (`Ctrl+F`), aperçu texte/image intégré et intégration au Shell Windows (`SHFileOperationW`, `ShellExecuteW`).

## Architecture du workspace

```text
hyper-explorer/
├── assets/                   # Icône Windows de l'application
└── crates/
    ├── indexer-core/         # Arène SoA, lecture MFT/USN, parseur de requêtes, fallback jwalk
    ├── content-search/       # Recherche full-text parallèle annulable (grep-searcher)
    ├── ntfs-service/         # Service Windows privilégié diffusant l'index via Named Pipe
    └── explorer-app/         # Interface desktop egui/eframe et client IPC
```

En mode NTFS temps réel, `ntfs-service` tourne avec des privilèges élevés et expose les snapshots et deltas USN sur le tube nommé `\\.\pipe\hyper_explorer_idx`, consommé par `explorer-app` sans nécessiter d'exécuter l'interface graphique en administrateur.

## Prérequis

- Windows 10 ou Windows 11 (x86-64)
- Toolchain Rust (édition 2021+, `cargo` et MSVC / Windows SDK)

## Compilation et lancement

### Mode standard (sans droits administrateur)

```powershell
cargo run --release -p explorer-app
```

### Mode NTFS MFT temps réel (indexation complète des volumes)

1. Lancer le service dans un terminal **Administrateur** :

```powershell
cargo run --release -p ntfs-service -- --console
```

2. Lancer l'interface graphique dans un terminal utilisateur classique :

```powershell
cargo run --release -p explorer-app
```

### Compiler l'ensemble du workspace

```powershell
cargo build --release --workspace
```

## Tests et benchmark

Le workspace inclut des tests unitaires pour l'index SoA, les filtres de requête, la recherche full-text et un benchmark de latence sur 1 000 000 d'entrées :

```powershell
cargo test --workspace
```

## Licence

Distribué sous licence [MIT](LICENSE).
