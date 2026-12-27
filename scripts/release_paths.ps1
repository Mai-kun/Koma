# Dot-source before cargo build --locked --release in a fresh Windows build shell.
# Keep local profile, dependency and workspace paths out of Rust diagnostics.
if ($env:RUSTFLAGS -or $env:CARGO_ENCODED_RUSTFLAGS) {
    throw 'Review existing Rust flags before preparing a release'
}
$komaCargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $env:USERPROFILE '.cargo' }
$komaRoots = @(
    @($env:USERPROFILE, '/build/user'),
    @((Resolve-Path -LiteralPath $komaCargoHome).Path, '/build/cargo'),
    @($PWD.Path, '/build/koma')
)
$komaFlags = foreach ($rootPair in $komaRoots) {
    foreach ($path in @($rootPair[0], $rootPair[0].Replace('\','/'))) {
        "--remap-path-prefix=$path=$($rootPair[1])"
        "--remap-path-prefix=\\?\$path=$($rootPair[1])"
    }
}
$env:CARGO_ENCODED_RUSTFLAGS = $komaFlags -join [char]31
