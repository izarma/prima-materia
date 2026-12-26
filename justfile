set shell := ["bash", "-euo", "pipefail", "-c"]

# Default listen address used by both `server` and `client`.
server_addr := "127.0.0.1:42069"
max_clients := "1024"

# Local network impairment defaults (applied to loopback).
net_iface := "lo"
net_delay := "400ms"
net_jitter := "150ms"
net_loss := "30%"
net_reorder := "10%"
net_duplicate := "2%"

alias b := build
alias c := run-client
alias s := run-server
alias t := test
alias ni := net-impair
alias nc := net-clear

[private]
default:
    @just --list

build:
    cargo build --workspace --all-targets
check:
    cargo check --workspace --all-targets
clean:
    cargo clean
test:
    cargo test --workspace --all-targets
clippy:
    cargo clippy --workspace --all-targets --all-features -- -D clippy::pedantic
doc:
    cargo doc --workspace --no-deps --open

# Run the dedicated server.
run-server addr=server_addr clients=max_clients:
    cargo run -p server -- --addr "{{addr}}" --max-clients "{{clients}}"
# Run the game client.
run-client server=server_addr:
    cargo run -p client -- --server "{{server}}"

# Add latency/jitter/loss to local loopback traffic (requires sudo and tc).
net-impair delay=net_delay jitter=net_jitter loss=net_loss iface=net_iface reorder=net_reorder duplicate=net_duplicate:
    sudo tc qdisc replace dev "{{iface}}" root netem delay "{{delay}}" "{{jitter}}" loss "{{loss}}" reorder "{{reorder}}" duplicate "{{duplicate}}"
# Remove the local network impairment added by `net-impair`.
net-clear iface=net_iface:
    sudo tc qdisc del dev "{{iface}}" root 2>/dev/null || true
