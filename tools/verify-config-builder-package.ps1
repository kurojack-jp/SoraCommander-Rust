if ($args.Count -ne 2) {
    [Console]::Error.WriteLine('Usage: verify-config-builder-package.ps1 <absolute-extracted-root> <expected-manifest-sha256>')
    exit 2
}
$candidateRoot, $expectedSha256 = $args
if ($candidateRoot -isnot [string] -or $candidateRoot.Length -eq 0 -or $candidateRoot.Contains('"')) {
    [Console]::Error.WriteLine('[HOLD] An absolute candidate directory is required.')
    exit 1
}
if ($expectedSha256 -isnot [string] -or $expectedSha256 -cnotmatch '\A[0-9a-f]{64}\z') {
    [Console]::Error.WriteLine('[HOLD] Expected manifest SHA-256 must be 64 lowercase hexadecimal digits.')
    exit 1
}

$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $false
$verifierExe = Join-Path $PSScriptRoot '..\target\debug\sora-commander-rust.exe'
try {
    if (-not (Test-Path -LiteralPath $verifierExe -PathType Leaf)) {
        [Console]::Error.WriteLine('[HOLD] Rust executable missing. Build with cargo build --locked --offline.')
        exit 3
    }
    $global:LASTEXITCODE = 3
    & $verifierExe --verify-config-builder-package $candidateRoot $expectedSha256
    exit $global:LASTEXITCODE
} catch {
    [Console]::Error.WriteLine('[HOLD] Rust verifier could not be started.')
    exit 3
}
