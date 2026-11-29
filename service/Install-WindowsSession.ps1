#Requires -Version 5.1
#Requires -RunAsAdministrator
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Executable,
    [Parameter(Mandatory)][ValidatePattern('^[0-9a-fA-F]{64}$')][string]$Sha256,
    [Parameter(Mandatory)][ValidatePattern('^(?-i:[0-9a-f]{2}(:[0-9a-f]{2}){31})$')][string]$Fingerprint,
    [Parameter(Mandatory)][ipaddress]$PeerAddress,
    [Parameter(Mandatory)][string]$InterfaceAlias,
    [Parameter(Mandatory)][ValidateSet('Private','Public','Domain')][string]$NetworkProfile
)
$ErrorActionPreference = 'Stop'
$env:PSModulePath = [Environment]::SystemDirectory + '\WindowsPowerShell\v1.0\Modules'
if ($PeerAddress.AddressFamily -ne [Net.Sockets.AddressFamily]::InterNetwork) { throw 'A single LAN IPv4 address is required.' }
if ([Management.Automation.WildcardPattern]::ContainsWildcardCharacters($InterfaceAlias)) { throw 'Specify a single interface.' }
$null = Get-NetAdapter -Name $InterfaceAlias -ErrorAction Stop
$sourceFile = Get-Item -LiteralPath $Executable
if ($sourceFile.PSIsContainer -or $sourceFile.Name -ne 'lan-mouse-session.exe') { throw 'Select the fixed-pairing lan-mouse-session.exe build.' }
$root = Join-Path ([Environment]::GetFolderPath('ProgramFiles')) 'Lan Mouse Session'
$private = Join-Path $root 'private'
$binary = Join-Path $root 'lan-mouse-session.exe'
$config = Join-Path $private 'config.toml'
$link = Join-Path ([Environment]::GetFolderPath('CommonPrograms')) 'Lan Mouse - Session.lnk'
$rule = 'LanMouse-FixedPairing-UDP-4242'
if ((Test-Path -LiteralPath $root) -or (Test-Path -LiteralPath $link) -or
    (Get-NetFirewallRule -Name $rule -ErrorAction SilentlyContinue)) {
    throw 'A session receiver, shortcut or firewall rule already exists. Existing settings were preserved.'
}

function Set-ReceiverAccess([string]$Path, [bool]$Directory, [bool]$PublicRead) {
    $admin = [Security.Principal.SecurityIdentifier]::new('S-1-5-32-544')
    $system = [Security.Principal.SecurityIdentifier]::new('S-1-5-18')
    $users = [Security.Principal.SecurityIdentifier]::new('S-1-5-32-545')
    $ownerRights = [Security.Principal.SecurityIdentifier]::new('S-1-3-4')
    if ($Directory) {
        $acl = [Security.AccessControl.DirectorySecurity]::new()
        $inherit = [Security.AccessControl.InheritanceFlags]'ContainerInherit,ObjectInherit'
    } else {
        $acl = [Security.AccessControl.FileSecurity]::new()
        $inherit = [Security.AccessControl.InheritanceFlags]::None
    }
    $acl.SetAccessRuleProtection($true, $false)
    $acl.SetOwner($admin)
    foreach ($sid in @($admin, $system)) {
        $acl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new($sid, 'FullControl', $inherit, 'None', 'Allow'))
    }
    if ($PublicRead) {
        $acl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new($users, 'ReadAndExecute', $inherit, 'None', 'Allow'))
    }
    # An inherited OWNER RIGHTS ACE also protects files created at runtime by the interactively elevated account.
    $acl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new($ownerRights, 'ReadPermissions', $inherit, 'None', 'Allow'))
    Set-Acl -LiteralPath $Path -AclObject $acl
    $actual = Get-Acl -LiteralPath $Path
    if (!$actual.AreAccessRulesProtected -or $actual.GetOwner([Security.Principal.SecurityIdentifier]) -ne $admin) {
        throw "The receiver ACL could not be verified at $Path."
    }
}

$madeRoot = $false
$madeLink = $false
$madeRule = $false
try {
    $null = New-Item -ItemType Directory -Path $root
    $madeRoot = $true
    Set-ReceiverAccess $root $true $true
    $null = New-Item -ItemType Directory -Path $private
    Set-ReceiverAccess $private $true $false
    [IO.File]::Copy($sourceFile.FullName, $binary, $false)
    if ((Get-FileHash -LiteralPath $binary -Algorithm SHA256).Hash -ne $Sha256) { throw 'The installed executable failed SHA-256 verification.' }
    Set-ReceiverAccess $binary $false $true
    $pairing = "[authorized_fingerprints]" + [Environment]::NewLine + '"' + $Fingerprint + '" = "Paired sender"' + [Environment]::NewLine
    [IO.File]::WriteAllText($config, $pairing, [Text.UTF8Encoding]::new($false))
    Set-ReceiverAccess $config $false $false
    $null = New-NetFirewallRule -Name $rule -DisplayName 'Lan Mouse session - paired sender' -Direction Inbound -Action Allow -Profile $NetworkProfile -Program $binary -Protocol UDP -LocalPort 4242 -RemoteAddress $PeerAddress.IPAddressToString -InterfaceAlias $InterfaceAlias -EdgeTraversalPolicy Block
    $madeRule = $true
    $shortcut = (New-Object -ComObject WScript.Shell).CreateShortcut($link)
    $shortcut.TargetPath = $binary
    $shortcut.WorkingDirectory = $root
    $shortcut.Description = 'Start the paired Lan Mouse receiver for this Windows sign-in.'
    $shortcut.Save()
    $madeLink = $true
    # SLDF_RUNAS_USER uses the ordinary Windows elevation prompt when the user starts the link.
    $bytes = [IO.File]::ReadAllBytes($link)
    if ($bytes.Length -lt 76 -or [BitConverter]::ToUInt32($bytes, 0) -ne 76) { throw 'Invalid shell link.' }
    $bytes[21] = $bytes[21] -bor 0x20
    [IO.File]::WriteAllBytes($link, $bytes)
    Set-ReceiverAccess $link $false $true
    Write-Output "Installed $binary"
} catch {
    $failure = $_
    if ($madeLink) { Remove-Item -LiteralPath $link -ErrorAction Continue }
    if ($madeRule) { Remove-NetFirewallRule -Name $rule -ErrorAction Continue }
    if ($madeRoot) {
        # Only remove files that this attempt created. Preserve an unexpectedly nonempty directory.
        foreach ($file in @($config, $binary)) {
            if (Test-Path -LiteralPath $file -PathType Leaf) { Remove-Item -LiteralPath $file -ErrorAction Continue }
        }
        foreach ($directory in @($private, $root)) {
            if ([IO.Directory]::Exists($directory) -and ![IO.Directory]::GetFileSystemEntries($directory).Length) {
                [IO.Directory]::Delete($directory)
            }
        }
    }
    throw $failure
}
