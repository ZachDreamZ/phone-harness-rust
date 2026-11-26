$ErrorActionPreference = "Continue"
Set-Location "D:\workspace\universal-phone-harness-rust"
git init -b main 2>&1 | ForEach-Object { Write-Output $_ }
git add . 2>&1 | ForEach-Object { Write-Output $_ }
git status --short 2>&1 | ForEach-Object { Write-Output ("  " + $_) }
git commit -m "Initial Rust phone harness MCP: 40 tools, rmcp 3.12, neon docs" 2>&1 | ForEach-Object { Write-Output $_ }
gh repo create phone-harness-rust --public --source=. --remote=origin --push 2>&1 | ForEach-Object { Write-Output $_ }
Write-Output ("exit=" + $LASTEXITCODE)
