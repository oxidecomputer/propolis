#!/bin/bash
#:
#: name = "falcon-linux"
#: variety = "basic"
#: target = "ubuntu-22.04"
#: rust_toolchain = true
#: output_rules = [
#:   "/work/release/*",
#: ]
#:
#: [[publish]]
#: series = "falcon-linux"
#: name = "propolis-server"
#: from_output = "/work/release/propolis-server"
#:
#: [[publish]]
#: series = "falcon-linux"
#: name = "propolis-server.sha256.txt"
#: from_output = "/work/release/propolis-server.sha256.txt"

set -o errexit
set -o pipefail
set -o xtrace

cargo --version
rustc --version

# install_builder_prerequisites.sh does not install libssl-dev. The
# openssl-sys crate needs it to build on Linux.
banner prerequisites
./tools/install_builder_prerequisites.sh -y
sudo apt-get install -y libssl-dev

# This is the Linux build of the server that the falcon job builds for
# illumos. The job only builds the binary. It cannot start a guest, because
# buildomat runners do not have /dev/kvm.
banner build
cargo build --features falcon --release -p propolis-server

OUTDIR=/work/release
mkdir -p $OUTDIR
cp target/release/propolis-server $OUTDIR/propolis-server

cd $OUTDIR
sha256sum propolis-server | awk '{print $1}' > propolis-server.sha256.txt
