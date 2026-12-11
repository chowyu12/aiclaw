# Run on a fresh Windows CI profile. The test installs both desktop releases.
param(
    [Parameter(Mandatory = $true)][string]$Installer,
    [Parameter(Mandatory = $true)][string]$Destination
)
$ErrorActionPreference = 'Stop'
$Installer = (Resolve-Path $Installer).Path
$legacyKey = 'HKCU:\Software\94aa0d67-c892-5967-97f0-1ad87cda785f'
$uninstallRoot = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall'
$legacyUninstallKey = Join-Path $uninstallRoot '94aa0d67-c892-5967-97f0-1ad87cda785f'
$nativeUninstallKey = Join-Path $uninstallRoot 'AIClaw'
$agentHome = Join-Path $env:APPDATA 'aiclaw\agent-home'
$appDb = Join-Path $env:USERPROFILE '.aiclaw\aiclaw.db'
$sessionsDb = Join-Path $agentHome 'sessions.db'
foreach ($path in @($Destination, $legacyKey, $legacyUninstallKey, $nativeUninstallKey, $sessionsDb, $appDb)) {
    if (Test-Path $path) { throw "Upgrade test needs a clean Windows profile: $path already exists" }
}

function Install-App([string]$Setup, [string]$Arguments) {
    $process = Start-Process -FilePath $Setup -ArgumentList $Arguments -PassThru
    if (!$process.WaitForExit(120000)) { $process.Kill(); throw 'Installer timed out' }
    if ($process.ExitCode -ne 0) { throw "Installer exited with $($process.ExitCode)" }
}

$legacyInstaller = Join-Path $env:RUNNER_TEMP 'AIClaw-v3.15.18-win-x64-setup.exe'
$legacyUrl = 'https://github.com/chowyu12/aiclaw/releases/download/v3.15.18/AIClaw-v3.15.18-win-x64-setup.exe'
curl.exe --fail --silent --show-error --location --retry 2 --proto '=https' --proto-redir '=https' --output $legacyInstaller $legacyUrl
if ($LASTEXITCODE -ne 0) { throw "Could not download published installer ($LASTEXITCODE)" }
$digest = '692e36e1112dfc15ef471ed86506cdf45c1b447c979cbf51598094994ca63279'
if ((Get-FileHash $legacyInstaller -Algorithm SHA256).Hash -ne $digest) {
    throw 'Published Electron installer digest did not match'
}
Install-App $legacyInstaller "/S /currentuser /D=$Destination"
if ((Get-ItemPropertyValue $legacyKey 'InstallLocation') -ne $Destination) {
    throw 'Electron did not register the expected per-user install path'
}
if (!(Test-Path $legacyUninstallKey)) { throw 'Electron uninstaller registration is missing' }

# Use the installed Go binary to initialize the same local databases that Rust opens.
$legacyAgent = Join-Path $Destination 'resources\claw-agent.exe'
$rpc = Join-Path $env:RUNNER_TEMP 'aiclaw-upgrade-initialize.jsonl'
$rpcLog = Join-Path $env:RUNNER_TEMP 'aiclaw-upgrade-initialize-output.jsonl'
'{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}' | Set-Content -Encoding utf8NoBOM $rpc
$agent = Start-Process $legacyAgent -ArgumentList "serve `"--data-home=$agentHome`" `"--app-db=$appDb`"" `
    -RedirectStandardInput $rpc -RedirectStandardOutput $rpcLog -PassThru
if (!$agent.WaitForExit(20000)) { $agent.Kill(); throw 'Legacy Agent did not exit after input closed' }
if ($agent.ExitCode -ne 0 -or !(Test-Path $sessionsDb)) {
    Get-Content $rpcLog -ErrorAction SilentlyContinue
    throw "Legacy Agent could not initialize history ($($agent.ExitCode))"
}
$env:AICLAW_UPGRADE_DB = $sessionsDb
@'
import { DatabaseSync } from 'node:sqlite';
const db = new DatabaseSync(process.env.AICLAW_UPGRADE_DB);
try {
  db.prepare("INSERT INTO sessions(id,title,created_at,updated_at,messages) VALUES (?, ?, 1, 1, ?)")
    .run('upgrade-fixture', 'Conversation before upgrade', JSON.stringify([{ role: 'user', content: 'Historical message' }]));
  db.prepare("INSERT INTO work_state(session_id,kind,body) VALUES (?, 'goal', ?)").run('upgrade-fixture', '{"status":"active"}');
} finally {
  db.close();
}
'@ | node --input-type=module -
if ($LASTEXITCODE -ne 0) { throw 'Could not seed the legacy session fixture' }

# Let the new installer find the old install on its own.
Install-App $Installer '/S'
foreach ($path in @($legacyKey, $legacyUninstallKey, $legacyAgent, (Join-Path $Destination 'AIClaw.exe'), (Join-Path $Destination 'Uninstall AIClaw.exe'))) {
    if (Test-Path $path) { throw "Legacy registration or executable survived the replacement: $path" }
}
$registration = Get-ItemProperty $nativeUninstallKey
if ($registration.InstallLocation.Trim('"') -ne $Destination -or $registration.MainBinaryName -ne 'aiclaw-desktop.exe') {
    throw 'Tauri did not register the migrated install location'
}
$shortcutReader = New-Object -ComObject WScript.Shell
foreach ($folder in @([Environment]::GetFolderPath('DesktopDirectory'), [Environment]::GetFolderPath('Programs'))) {
    $shortcut = Join-Path $folder 'AIClaw.lnk'
    if (!(Test-Path $shortcut) -or $shortcutReader.CreateShortcut($shortcut).TargetPath -ne (Join-Path $Destination 'aiclaw-desktop.exe')) {
        throw "AIClaw shortcut does not point to the migrated application: $shortcut"
    }
}
$app = Start-Process (Join-Path $Destination 'aiclaw-desktop.exe') -PassThru
try {
    @'
import assert from 'node:assert/strict';
import { DatabaseSync } from 'node:sqlite';
import { setTimeout as sleep } from 'node:timers/promises';
const db = new DatabaseSync(process.env.AICLAW_UPGRADE_DB, { readOnly: true });
try {
  const goal = db.prepare("SELECT json_extract(body, '$.status') AS status FROM work_state WHERE session_id = 'upgrade-fixture'");
  const deadline = Date.now() + 25_000;
  while (goal.get().status !== 'paused' && Date.now() < deadline) await sleep(250);
  assert.equal(goal.get().status, 'paused', 'Rust startup must safely pause the unfinished legacy goal');
  const session = db.prepare("SELECT title,messages FROM sessions WHERE id = 'upgrade-fixture'").get();
  assert.equal(session.title, 'Conversation before upgrade');
  assert.deepEqual(JSON.parse(session.messages), [{ role: 'user', content: 'Historical message' }]);
} finally {
  db.close();
}
'@ | node --input-type=module -
    if ($LASTEXITCODE -ne 0) { throw 'Rust did not retain and recover the legacy chat history' }
    $app.Refresh()
    if ($app.HasExited) { throw "Replacement exited during startup ($($app.ExitCode))" }
} finally {
    if (!$app.HasExited) { Stop-Process -Id $app.Id -Force }
}
Write-Output 'Published Electron installer migrated in place and Rust reopened its saved conversation.'
