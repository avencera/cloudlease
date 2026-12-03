#!/bin/sh
# Installs common build tools, and with "rust" also the stable Rust toolchain for root, when a
# machine's boot data asks for prepare.toolchain, so its jobs need not install them each time;
# cloudlease installs it as /usr/local/sbin/cloudlease-toolchain.
#
# Rust goes to root's home, since a pool's jobs run as root with HOME=/root, and its tools are
# linked into /usr/local/bin so jobs find them without sourcing ~/.cargo/env. The toolchain is
# stable's minimal profile; a job's rust-toolchain.toml still installs its own pin and
# components on first use.
set -eu

toolchain=${1:-}
case "$toolchain" in
build-tools | rust) ;;
*)
	echo "toolchain: expected build-tools or rust, got '$toolchain'" >&2
	exit 2
	;;
esac

export DEBIAN_FRONTEND=noninteractive
# cloud-init or apt's daily timer may hold the dpkg lock at first boot
apt_get() {
	apt-get -q -o DPkg::Lock::Timeout=300 -o Acquire::Retries=3 "$@"
}
# the lock timeout covers dpkg but not the package lists apt-get update locks, so retry it
# for up to 5 minutes while apt's daily timer refreshes them
tries=0
until apt_get update; do
	tries=$((tries + 1))
	if [ "$tries" -ge 30 ]; then
		echo "toolchain: apt-get update kept failing" >&2
		exit 1
	fi
	sleep 10
done
apt_get install -y --no-install-recommends \
	build-essential pkg-config clang lld cmake git curl ca-certificates libssl-dev unzip

if [ "$toolchain" = rust ]; then
	export RUSTUP_HOME="${RUSTUP_HOME:-/root/.rustup}" CARGO_HOME="${CARGO_HOME:-/root/.cargo}"
	# a download into a file, since sh reading a failed curl's empty pipe would succeed
	installer=$(mktemp)
	curl --proto '=https' --tlsv1.2 -fsSL --retry 5 -o "$installer" https://sh.rustup.rs
	sh "$installer" -y --no-modify-path --profile minimal --default-toolchain stable
	rm -f "$installer"
	for tool in "$CARGO_HOME"/bin/*; do
		ln -sf "$tool" /usr/local/bin/
	done
	# an assignment, so a rustc that cannot run fails the step
	version=$("$CARGO_HOME/bin/rustc" --version)
	echo "toolchain: $version"
fi
echo "toolchain: $toolchain ready"
