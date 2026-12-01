#!/bin/sh
# Compile et installe le relais MagicPlus sur la VM (à lancer sur la VM, dans le dossier `relais/`
# copié depuis le dépôt). Rust est installé pour l'utilisateur courant s'il manque.
set -eu

if ! command -v cargo >/dev/null 2>&1; then
    curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal
fi
. "$HOME/.cargo/env"

command -v cc >/dev/null 2>&1 || sudo apt-get install -y build-essential

cargo build --release --locked
sudo install -m 0755 target/release/magicplus-relais /usr/local/bin/magicplus-relais
sudo install -m 0644 deploy/magicplus-relais.service /etc/systemd/system/magicplus-relais.service
sudo systemctl daemon-reload
sudo systemctl enable magicplus-relais
sudo systemctl restart magicplus-relais
sleep 1
curl -fsS http://127.0.0.1:8787/v1/info && echo
