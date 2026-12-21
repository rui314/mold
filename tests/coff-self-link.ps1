# Run from an x64 MSVC developer shell. Build the initial linker with the
# host toolchain, link mold twice with mold, then use the last generation
# to link and run a new program.
param([switch] $Release, [switch] $AllTargets, [switch] $ThinLTO)

$ErrorActionPreference = 'Stop'
$flags = $env:RUSTFLAGS
$incremental = $env:CARGO_INCREMENTAL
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
    $env:CARGO_INCREMENTAL = '0'
    cargo build @options
    if ($LASTEXITCODE) { throw 'failed to build the initial linker' }

    # Compile the target crates as LLVM bitcode. An explicit target keeps
    # the build scripts and procedural macros on the host toolchain.
    if ($ThinLTO) {
        $triple = 'x86_64-pc-windows-msvc'
        $options += '--target', $triple
        $env:RUSTFLAGS = "$flags -C linker-plugin-lto -C debuginfo=line-tables-only"
    }

    # Keep all compiler arguments and paths identical between self-links.
    # Otherwise Cargo's output directory changes and the object paths in
    # the PDB change with it. Use a new linker path for each test run.
    $dir = "$target\self-link-$([guid]::NewGuid())"
    New-Item -ItemType Directory $dir | Out-Null
    $link = "$dir\link.exe"
    $map = "$dir\mold.map"
    Copy-Item -LiteralPath $mold -Destination $link
    if ($ThinLTO) { $mold = "$target\$triple\$profileDir\mold.exe" }
    $pdb = [IO.Path]::ChangeExtension($mold, 'pdb')
    $linkOptions = @('-C', "linker=$link", '-C', 'linker-flavor=msvc',
                     '-C', 'link-arg=/debug:full', '-C', "link-arg=/map:$map")
    foreach ($stage in 1..3) {
        $version = & $link --version
        if ($LASTEXITCODE -or $version -notmatch '^mold .*compatible with link\.exe') {
            throw "stage $stage is not a working COFF linker"
        }
        Write-Host "Stage $stage ($link) $version"
        if ($stage -eq 3) { break }

        cargo rustc @options -- @linkOptions
        if ($LASTEXITCODE -or !(Test-Path -LiteralPath $map)) {
            throw "stage $stage failed to link mold"
        }
        if ($ThinLTO -and !(Select-String -Quiet -LiteralPath $map -Pattern ' lto\.\d+\.obj$')) {
            throw "stage $stage produced no symbols from LLVM bitcode"
        }

        if ($stage -eq 1) {
            # The first line in our map names the executable rustc actually
            # wrote. Moving that file forces Cargo to relink. Moving only
            # its copy in target/debug or target/release would not.
            $image = (Get-Content -LiteralPath $map -Encoding UTF8 -TotalCount 1).Trim()
            $pdbHash = (Get-FileHash -LiteralPath $pdb).Hash
            Move-Item -LiteralPath $image -Destination $link -Force
            Remove-Item -LiteralPath $map
        } else {
            if ((Get-FileHash -LiteralPath $link).Hash -ne (Get-FileHash -LiteralPath $mold).Hash) {
                throw 'stage 2 and stage 3 executables differ'
            }
            if ($pdbHash -ne (Get-FileHash -LiteralPath $pdb).Hash) {
                throw 'stage 2 and stage 3 PDBs differ'
            }
            Write-Host 'Stage 2 and stage 3 produced identical executables and PDBs'
            Copy-Item -LiteralPath $mold -Destination $link -Force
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
    $env:CARGO_INCREMENTAL = $incremental
    Pop-Location
}
