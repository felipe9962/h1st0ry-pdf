# Entorno de desarrollo: `. tools/dev-env.sh` (bash). Deja cargo/rustc, un `cc` y qemu-aarch64 en el PATH.
# La cadena de Rust vive en .toolchain/ (fuera de git); gcc, qemu y Python+numpy salen de nixpkgs.
_raiz="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
if [ ! -s "$_raiz/.toolchain/paths" ]; then
  _nx="nix --extra-experimental-features nix-command --extra-experimental-features flakes"
  {
    echo "H1_GCC=$($_nx build --no-link --print-out-paths 'nixpkgs#gcc^out')"
    echo "H1_QEMU=$($_nx build --no-link --print-out-paths 'nixpkgs#qemu-user^out')"
    echo "H1_PY=$($_nx build --no-link --print-out-paths --impure --expr 'with import (builtins.getFlake "nixpkgs") {}; python3.withPackages (p: [ p.numpy ])')"
  } > "$_raiz/.toolchain/paths"
fi
. "$_raiz/.toolchain/paths"
export RUSTUP_HOME="$_raiz/.toolchain/rustup" CARGO_HOME="$_raiz/.toolchain/cargo"
export PATH="$RUSTUP_HOME/toolchains/stable-x86_64-unknown-linux-gnu/bin:$H1_GCC/bin:$H1_QEMU/bin:$H1_PY/bin:$PATH"
unset _raiz _nx
