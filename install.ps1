<#
.SYNOPSIS
    Non-invasive installer / uninstaller for WinTinyLinux.
.DESCRIPTION
    Checks whether the user already has a working `wsl`, `docker`, or Explorer `Linux` entry.
    Existing working tools are NEVER overwritten unless `-Force` is explicitly specified.
#>
param(
    [switch]$Force,
    [switch]$Uninstall
)

$ErrorActionPreference = "Stop"
$Root = Split-Path -Parent $MyInvocation.MyCommand.Path
$BinDir = Join-Path $Root "bin"
$OurLinuxGuid = "{7A6B2C3D-4E5F-4610-9123-456789ABCDEF}"
$OurDistroGuid = "{7A6B2C3D-4E5F-4610-9123-456789ABCD01}"
$MsLinuxGuid = "{B2B4A4D1-2754-4140-A2EB-9A76D9D7CDC6}"
$LocalLinuxDir = Join-Path $env:USERPROFILE ".wtl-linux"

function Broadcast-EnvChange {
    Add-Type -Namespace WtlEnv -Name Native -MemberDefinition '[DllImport("user32.dll", SetLastError=true, CharSet=CharSet.Auto)] public static extern IntPtr SendMessageTimeout(IntPtr hWnd, uint Msg, UIntPtr wParam, string lParam, uint fuFlags, uint uTimeout, out UIntPtr lpdwResult);' -ErrorAction SilentlyContinue
    $res = [UIntPtr]::Zero
    [WtlEnv.Native]::SendMessageTimeout([IntPtr]0xffff, 0x001A, [UIntPtr]::Zero, "Environment", 2, 3000, [ref]$res) | Out-Null
}

function Test-ExistingWslWorks {
    $sysWsl = Join-Path $env:SystemRoot "System32\wsl.exe"
    if (-not (Test-Path $sysWsl)) { return $false }
    try {
        $p = Start-Process -FilePath $sysWsl -ArgumentList "--status" -NoNewWindow -Wait -PassThru -RedirectStandardOutput "$env:TEMP\wtl_wsl_chk.out" -RedirectStandardError "$env:TEMP\wtl_wsl_chk.err"
        return ($p.ExitCode -eq 0)
    } catch {
        return $false
    }
}

function Test-ExistingDockerWorks {
    $cmds = Get-Command docker.exe -All -ErrorAction SilentlyContinue | Where-Object { $_.Source -notlike "$BinDir*" }
    if ($cmds) { return $true }
    if (Test-Path "\\.\pipe\docker_engine") { return $true }
    return $false
}

if ($Uninstall) {
    Write-Host "[WinTinyLinux] 正在卸载并还原系统配置..." -ForegroundColor Yellow

    # 1. Remove from User PATH
    $userPath = [Environment]::GetEnvironmentVariable("Path", "User")
    if ($userPath) {
        $parts = $userPath -split ";" | Where-Object { $_ -and ($_ -ne $BinDir) }
        [Environment]::SetEnvironmentVariable("Path", ($parts -join ";"), "User")
    }

    # 2. Remove logon autostart
    Remove-ItemProperty -Path "HKCU:\Software\Microsoft\Windows\CurrentVersion\Run" -Name "WinTinyWSL" -ErrorAction SilentlyContinue

    # 3. Remove Explorer sidebar entries and restore Microsoft's Linux icon if hidden
    Remove-Item -Path "HKCU:\Software\Classes\CLSID\$OurLinuxGuid" -Recurse -Force -ErrorAction SilentlyContinue
    Remove-Item -Path "HKCU:\Software\Classes\CLSID\$OurDistroGuid" -Recurse -Force -ErrorAction SilentlyContinue
    Remove-Item -Path "HKCU:\Software\Microsoft\Windows\CurrentVersion\Explorer\Desktop\NameSpace\$OurLinuxGuid" -Recurse -Force -ErrorAction SilentlyContinue
    Remove-ItemProperty -Path "HKCU:\Software\Classes\CLSID\$MsLinuxGuid" -Name "System.IsPinnedToNameSpaceTree" -ErrorAction SilentlyContinue

    Broadcast-EnvChange
    Write-Host "[WinTinyLinux] 卸载完成（未删除你的 Linux 磁盘镜像与项目文件）。" -ForegroundColor Green
    exit 0
}

if (-not (Test-Path $BinDir)) {
    Write-Error "未找到 $BinDir 目录，请先编译或下载 Release 二进制到 bin\。"
    exit 1
}

Write-Host "[WinTinyLinux] 正在检测当前系统环境..." -ForegroundColor Cyan
$hasWsl = Test-ExistingWslWorks
$hasDocker = Test-ExistingDockerWorks
Write-Host ("  - 原生 WSL2 状态: " + $(if ($hasWsl) { "已安装且可用（将保留不替换）" } else { "未安装或不可用" }))
Write-Host ("  - 原生 Docker 状态: " + $(if ($hasDocker) { "已安装（将保留不替换）" } else { "未安装" }))

# 1. Non-invasive User PATH registration
$userPath = [Environment]::GetEnvironmentVariable("Path", "User")
$parts = @()
if ($userPath) { $parts = $userPath -split ";" | Where-Object { $_ -and ($_ -ne $BinDir) } }

if ($Force -or (-not $hasWsl -and -not $hasDocker)) {
    $newPath = (@($BinDir) + $parts) -join ";"
    Write-Host "[PATH] 本机无可用 WSL/Docker（或指定了 -Force），已将 bin\ 置于用户 PATH 首位。" -ForegroundColor Green
} else {
    $newPath = ($parts + @($BinDir)) -join ";"
    Write-Host "[PATH] 检测到已有 WSL/Docker，已将 bin\ 追加至用户 PATH 末尾（不覆盖你原有命令）。" -ForegroundColor Yellow
}
[Environment]::SetEnvironmentVariable("Path", $newPath, "User")

# 2. Explorer `Linux` sidebar entry (only replace if Microsoft WSL isn't working or -Force)
if ($Force -or (-not $hasWsl)) {
    New-Item -ItemType Directory -Path $LocalLinuxDir -Force | Out-Null
    $clsid = "HKCU:\Software\Classes\CLSID\$OurLinuxGuid"
    New-Item -Path $clsid -Force | Out-Null
    Set-ItemProperty -Path $clsid -Name "(Default)" -Value "Linux"
    Set-ItemProperty -Path $clsid -Name "System.IsPinnedToNameSpaceTree" -Value 1 -Type DWord
    Set-ItemProperty -Path $clsid -Name "SortOrderIndex" -Value 0x77 -Type DWord
    New-Item -Path "$clsid\DefaultIcon" -Force | Out-Null
    Set-ItemProperty -Path "$clsid\DefaultIcon" -Name "(Default)" -Value "%SystemRoot%\System32\imageres.dll,-109"
    New-Item -Path "$clsid\InProcServer32" -Force | Out-Null
    Set-ItemProperty -Path "$clsid\InProcServer32" -Name "(Default)" -Value "%SystemRoot%\System32\shell32.dll"
    Set-ItemProperty -Path "$clsid\InProcServer32" -Name "ThreadingModel" -Value "Apartment"
    New-Item -Path "$clsid\Instance" -Force | Out-Null
    Set-ItemProperty -Path "$clsid\Instance" -Name "CLSID" -Value "{0E5AAE11-A475-4c5b-AB00-C66DE400274E}"
    New-Item -Path "$clsid\Instance\InitPropertyBag" -Force | Out-Null
    Set-ItemProperty -Path "$clsid\Instance\InitPropertyBag" -Name "Attributes" -Value 0x11 -Type DWord
    Set-ItemProperty -Path "$clsid\Instance\InitPropertyBag" -Name "TargetFolderPath" -Value $LocalLinuxDir
    New-Item -Path "$clsid\ShellFolder" -Force | Out-Null
    Set-ItemProperty -Path "$clsid\ShellFolder" -Name "FolderValueFlags" -Value 0x28 -Type DWord
    Set-ItemProperty -Path "$clsid\ShellFolder" -Name "Attributes" -Value 0xF080004D -Type DWord
    New-Item -Path "HKCU:\Software\Microsoft\Windows\CurrentVersion\Explorer\Desktop\NameSpace\$OurLinuxGuid" -Force | Out-Null
    Set-ItemProperty -Path "HKCU:\Software\Microsoft\Windows\CurrentVersion\Explorer\Desktop\NameSpace\$OurLinuxGuid" -Name "(Default)" -Value "Linux"
    Write-Host "[Explorer] 已注册左侧栏 Linux 入口（仅 HKCU 用户态）。" -ForegroundColor Green
} else {
    Write-Host "[Explorer] 已跳过资源管理器 Linux 入口（保留你现有的原生 WSL 入口）。" -ForegroundColor Yellow
}

# 3. Register daemon logon autostart (if not already registered)
$runKey = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Run"
$existingRun = (Get-ItemProperty -Path $runKey -Name "WinTinyWSL" -ErrorAction SilentlyContinue).WinTinyWSL
if (-not $existingRun -or $Force) {
    $daemonExe = Join-Path $BinDir "wintinyvm-ui.exe"
    Set-ItemProperty -Path $runKey -Name "WinTinyWSL" -Value "`"$daemonExe`" --daemon"
    Write-Host "[Autostart] 已注册登录自启静默后台服务（含右下角托盘企鹅图标）。" -ForegroundColor Green
}

Broadcast-EnvChange
Write-Host "`n安装完成！新开终端即可使用 wsl-dashboard / docker-desktop / wintinyvm-ui / wsl / docker。" -ForegroundColor Cyan
