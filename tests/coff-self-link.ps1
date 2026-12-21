# Run from an x64 MSVC developer shell. Build the initial linker with the
# host toolchain, link mold twice with mold, then use the last generation
# to link and run a new program.
param([switch] $Release, [switch] $AllTargets, [switch] $ThinLTO)

$ErrorActionPreference = 'Stop'
$flags = $env:RUSTFLAGS
Push-Location "$PSScriptRoot\.."
try {
    $options = @('--locked', '-p', 'mold', '--bin', 'mold')
    if (!$AllTargets) {
        $options += '--no-default-features', '--features', 'x86_64,macho-x86_64,coff-x86_64'
    }
    $profileDir = 'debug'
    if ($Release) {
        $options += '--release'
        $profileDir = 'release'
    }

    $metadata = cargo metadata --locked --format-version 1 --no-deps | ConvertFrom-Json
    if ($LASTEXITCODE) { throw 'cargo metadata failed' }
    $target = $metadata.target_directory
    $mold = "$target\$profileDir\mold.exe"
    cargo build @options
    if ($LASTEXITCODE) { throw 'failed to build the initial linker' }

    # Compile the target crates as LLVM bitcode. An explicit target keeps
    # the build scripts and procedural macros on the host toolchain.
    if ($ThinLTO) {
        $triple = 'x86_64-pc-windows-msvc'
        $options += '--target', $triple
        $env:RUSTFLAGS = "$flags -C linker-plugin-lto -C debuginfo=line-tables-only"
    }

    # A new linker path also changes Cargo's fingerprint, so rerunning
    # this test cannot reuse either self-link from an earlier invocation.
    $dir = "$target\self-link-$([guid]::NewGuid())"
    foreach ($stage in 1..3) {
        $link = "$dir\stage$stage\link.exe"
        New-Item -ItemType Directory "$dir\stage$stage" | Out-Null
        Copy-Item $mold $link
        $version = & $link --version
        if ($LASTEXITCODE -or $version -notmatch '^mold .*compatible with link\.exe') {
            throw "stage $stage is not a working COFF linker"
        }
        Write-Host "Stage $stage ($link) $version"
        if ($stage -eq 3) { break }

        # Ask for a distinct map to check that rustc performed the link
        # with our arguments. Leave the PDB alongside the Cargo binary.
        $map = "$dir\stage$stage\mold.map"
        $linkOptions = @('-C', "linker=$link", '-C', 'linker-flavor=msvc',
                         '-C', 'link-arg=/debug:full', '-C', "link-arg=/map:$map")
        if ($ThinLTO) { $mold = "$target\$triple\$profileDir\mold.exe" }
        cargo rustc @options -- @linkOptions
        if ($LASTEXITCODE -or !(Test-Path -LiteralPath $map)) {
            throw "stage $stage failed to link mold"
        }
        if ($ThinLTO -and !(Select-String -Quiet -Path $map -Pattern ' lto\.\d+\.obj$')) {
            throw "stage $stage produced no symbols from LLVM bitcode"
        }
    }

    'fn main() { println!("linked by mold"); }' | Set-Content -Encoding ASCII "$dir\hello.rs"
    rustc -C "linker=$link" -C linker-flavor=msvc "$dir\hello.rs" -o "$dir\hello.exe"
    if ($LASTEXITCODE) { throw 'the last generation failed to link a Rust program' }
    $result = & "$dir\hello.exe"
    if ($LASTEXITCODE -or $result -ne 'linked by mold') { throw 'incorrect executable' }
    Remove-Item -Recurse -Force -LiteralPath $dir
} finally {
    $env:RUSTFLAGS = $flags
    Pop-Location
}
