# Pre-built zig-cc fixtures for the test suite. Compiling them on demand costs
# ~90s cold (zig builds musl/compiler-rt per target); building here caches the
# result in the store so CI reuses it. The build list mirrors SPECS in
# tests/fixtures/mod.rs, in its order; a missing entry fails the test that
# needs it.
{
  stdenv,
  zig,
}:
stdenv.mkDerivation {
  name = "formatelf-zig-fixtures";
  dontUnpack = true;
  # fixupPhase would shrink rpaths and strip, corrupting the fixtures.
  dontFixup = true;
  nativeBuildInputs = [ zig ];
  buildPhase = ''
    export ZIG_GLOBAL_CACHE_DIR=$TMPDIR/zig
    mkdir -p $out
    # build <name> <zig target> <source> <flags...>; the flags may name the
    # fixture and source directories as {dir} and {samples}.
    build() {
      local name=$1 target=$2 source=$3
      shift 3
      local flags=()
      for f in "$@"; do flags+=("''${f//\{dir\}/$out}"); done
      for i in "''${!flags[@]}"; do flags[$i]="''${flags[$i]//\{samples\}/$samples}"; done
      zig cc -target "$target" "''${flags[@]}" "$samples/$source" -o "$out/$name"
    }
    samples=${./tests/samples}
    build exe-x86_64-le x86_64-linux-musl sample.c
    build exe-x86-le x86-linux-musl sample.c
    build so-aarch64-le aarch64-linux-musl sample.c -shared
    build so-ppc64-be powerpc64-linux-musl sample.c -shared
    build so-ppc-be powerpc-linux-musleabi sample.c -shared
    build obj-x86_64 x86_64-linux-musl sample.c -c
    build exe-dyn-le x86_64-linux-gnu sample.c -fPIE -pie -Wl,-rpath,/opt/custom/lib
    build exe-nopie-le x86_64-linux-gnu sample.c -no-pie -fno-pie -Wl,-rpath,/opt/custom/lib
    build exe-bigbss-le x86_64-linux-gnu sample_bigbss.c -fPIE -pie -Wl,-rpath,/opt/custom/lib
    build exe-i386-dyn-le x86-linux-gnu sample.c -fPIE -pie -Wl,-rpath,/opt/custom/lib
    build so-soname-le x86_64-linux-gnu sample.c -shared -Wl,-soname,libsample.so.1
    build exe-mips-be mips-linux-gnueabi sample.c -fPIE -pie
    build exe-bun-le x86_64-linux-gnu sample_bun.c -no-pie -fno-pie
  '';
  dontInstall = true;
}
