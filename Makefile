CARGO ?= cargo

.DEFAULT_GOAL := help
.PHONY: help build run service test check lint fmt clean

help: ## Affiche les commandes disponibles
	@echo "HyperExplorer - Commandes disponibles :"
	@echo "  make build     Compile l'ensemble du workspace en mode release"
	@echo "  make run       Lance l'application desktop (mode standard sans droits admin)"
	@echo "  make service   Lance le service NTFS MFT/USN en console (terminal Administrateur requis)"
	@echo "  make test      Execute les tests unitaires et le benchmark 1M d'entrees"
	@echo "  make check     Verifie la compilation du workspace sans produire de binaires"
	@echo "  make lint      Lance cargo clippy sur tous les crates"
	@echo "  make fmt       Verifie le formatage Rust (cargo fmt --check)"
	@echo "  make clean     Supprime target/"

build:
	$(CARGO) build --release --workspace

run:
	$(CARGO) run --release -p explorer-app

service:
	$(CARGO) run --release -p ntfs-service -- --console

test:
	$(CARGO) test --workspace

check:
	$(CARGO) check --workspace --all-targets

lint:
	$(CARGO) clippy --workspace --all-targets

fmt:
	$(CARGO) fmt --all -- --check

clean:
	$(CARGO) clean
