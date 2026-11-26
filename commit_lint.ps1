$ErrorActionPreference = "Continue"
Remove-Item -LiteralPath "D:\workspace\universal-phone-harness-rust\rebuild.ps1" -Force -ErrorAction SilentlyContinue
Set-Location "D:\workspace\universal-phone-harness-rust"
git add -A 2>&1 | Out-Null
git commit -m "chore: apply clippy fixes, keep schema-compatible field" 2>&1 | ForEach-Object { Write-Output $_ }
git push 2>&1 | ForEach-Object { Write-Output $_ }
Write-Output "--- status ---"
git status --short 2>&1 | ForEach-Object { Write-Output $_ }
