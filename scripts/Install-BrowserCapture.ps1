[CmdletBinding()]
param(
    [Parameter(Mandatory)]
    [ValidateSet('Edge', 'Chrome')]
    [string] $Browser,

    [Parameter(Mandatory)]
    [ValidatePattern('^[a-p]{32}$')]
    [string] $ExtensionId,

    [Parameter(Mandatory)]
    [uri] $CanvasOrigin,

    [Parameter(Mandatory)]
    [uint64[]] $CourseId
)

$ErrorActionPreference = 'Stop'
$hostName = 'com.canvasmcp.browser_capture'
$root = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
$exe = (Resolve-Path -LiteralPath (Join-Path $root 'target\release\canvas-mcp.exe')).Path
if (-not $CanvasOrigin.IsAbsoluteUri -or $CanvasOrigin.Scheme -ne 'https' -or
    !$CanvasOrigin.Host -or $CanvasOrigin.AbsolutePath -ne '/' -or
    $CanvasOrigin.UserInfo -or $CanvasOrigin.Query -or $CanvasOrigin.Fragment) {
    throw 'Enter the HTTPS origin from a Canvas course page, with the course path removed.'
}
$origin = $CanvasOrigin.GetLeftPart([System.UriPartial]::Authority)
$distinct = @($CourseId | Sort-Object -Unique)
if ($distinct.Count -lt 1 -or $distinct.Count -gt 5 -or $distinct -contains 0 -or
    $distinct.Count -ne $CourseId.Count) {
    throw 'Enter one to five distinct, positive course IDs.'
}

$folder = Join-Path $env:LOCALAPPDATA 'CanvasMcp\BrowserCapture'
$bridgeFile = Join-Path $folder 'bridge.json'
$manifestFile = Join-Path $folder 'native-host.json'
$registryBase = if ($Browser -eq 'Edge') {
    'Software\Microsoft\Edge\NativeMessagingHosts'
} else {
    'Software\Google\Chrome\NativeMessagingHosts'
}
$registryKey = "$registryBase\$hostName"
$existingKey = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey($registryKey)
if ($null -ne $existingKey) {
    try {
        $oldManifest = $existingKey.GetValue('')
        if ($null -ne $oldManifest -and $oldManifest -ne $manifestFile) {
            throw 'A different CanvasMCP browser bridge is already registered in this browser.'
        }
    } finally {
        $existingKey.Dispose()
    }
}
if (Test-Path -LiteralPath $bridgeFile) {
    $existing = Get-Content -LiteralPath $bridgeFile -Raw | ConvertFrom-Json
    $sameCourses = (($existing.courses | Sort-Object) -join ',') -eq ($distinct -join ',')
    if ($existing.extension_id -ne $ExtensionId -or $existing.origin -ne $origin -or -not $sameCourses) {
        throw 'A browser capture profile already exists for another extension or course scope. Keep that cache or archive the BrowserCapture folder before reconfiguring.'
    }
}

$null = New-Item -ItemType Directory -Force -Path $folder
$encoding = [System.Text.UTF8Encoding]::new($false)
$bridge = [ordered]@{ extension_id = $ExtensionId; origin = $origin; courses = $distinct }
$manifest = [ordered]@{
    name = $hostName
    description = 'Local CanvasMCP browser snapshot receiver'
    path = $exe
    type = 'stdio'
    allowed_origins = @("chrome-extension://$ExtensionId/")
}
[System.IO.File]::WriteAllText($bridgeFile, ($bridge | ConvertTo-Json -Depth 4), $encoding)
[System.IO.File]::WriteAllText($manifestFile, ($manifest | ConvertTo-Json -Depth 4), $encoding)
$key = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey($registryKey)
try {
    $key.SetValue('', $manifestFile)
} finally {
    $key.Dispose()
}

Write-Output "CanvasMCP browser bridge registered for $Browser."
Write-Output "Local cache directory: $folder"
Write-Output 'Open a selected Canvas course in your own student account, then open the extension and choose Enable automatic refresh.'
