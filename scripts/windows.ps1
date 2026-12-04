# Windows-only Makefile helpers: cmd.exe cannot run the POSIX tools (cp, rm,
# find) used by the recipes, so these actions go through PowerShell instead.
# Usage: powershell -NoProfile -ExecutionPolicy Bypass -File scripts/windows.ps1
#            -Action <dist|prune|distclean> [-Source PATH] [-Dest PATH]

param(
    [Parameter(Mandatory = $true)]
    [ValidateSet('dist', 'prune', 'distclean')]
    [string]$Action,

    [string]$Source = '',
    [string]$Dest = ''
)

$ErrorActionPreference = 'SilentlyContinue'

switch ($Action) {
    'dist' {
        New-Item -ItemType Directory -Force -Path (Split-Path -Parent $Dest) | Out-Null
        Copy-Item -Force -Path $Source -Destination $Dest
        Write-Host "Copied: $Dest"
    }

    'prune' {
        Remove-Item -Recurse -Force -Path 'target/*/incremental', 'target/*/examples'
        Get-ChildItem -Path 'target' -Recurse -File -Filter '*.pdb' | Remove-Item -Force

        Get-ChildItem -Path 'target/*/deps' -File |
            Where-Object { $_.Name -match '^(get_srt_gui|pipeline_integration)-[0-9a-f]+$' } |
            Group-Object -Property { $_.DirectoryName + '|' + ($_.Name -replace '-[0-9a-f]+$', '') } |
            ForEach-Object {
                $_.Group |
                    Sort-Object -Property LastWriteTime -Descending |
                    Select-Object -Skip 1 |
                    Remove-Item -Force
            }

        Write-Host 'Pruned intermediate artifacts.'
    }

    'distclean' {
        Remove-Item -Recurse -Force -Path 'dist'
        Write-Host 'Removed dist/'
    }
}
