$ErrorActionPreference = "Continue"
Set-Location "D:\workspace\universal-phone-harness-rust"
Remove-Item -LiteralPath "assets\logo.png","assets\logo.html" -Force -ErrorAction SilentlyContinue
git add -A 2>&1 | ForEach-Object { Write-Output $_ }
git commit -m "fix: center logo as resolution-independent SVG" 2>&1 | ForEach-Object { Write-Output $_ }
git push 2>&1 | ForEach-Object { Write-Output $_ }
Write-Output "--- files ---"
Get-ChildItem assets | ForEach-Object { Write-Output ("  " + $_.Name + "  " + $_.Length + " B") }
Write-Output "--- status ---"
git status --short 2>&1 | ForEach-Object { Write-Output $_ }
