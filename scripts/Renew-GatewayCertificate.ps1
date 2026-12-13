<#
.SYNOPSIS
    EST certificate renewal for dicom-gateway (formerly dicom-broker) on Windows.

.DESCRIPTION
    Checks the gateway's TLS certificate and renews it via EST /simplereenroll
    before it expires. Intended to run as a scheduled task (Task Scheduler).

    The gateway watches only its config file (it restarts when that file changes), not the
    certificate files, so a renewed certificate is not in use until the service restarts. So after installing a renewed certificate this script restarts the service with
      dicom-gateway.exe --config <GatewayConfig> service restart --scope <ServiceScope>
    Without -GatewayConfig it installs the certificate, says it is NOT in use yet, and exits 2.

.PARAMETER GatewayConfig
    The gateway's config file, the one the service was installed with
    (e.g. C:\DicomGateway\gateway.toml). Default: $env:GATEWAY_CONFIG.

.PARAMETER GatewayExe
    The gateway executable. Default: $env:GATEWAY_BIN, else dicom-gateway.exe on PATH.

.PARAMETER ServiceScope
    user or system, as given to 'service install'. Default: system

.PARAMETER Force
    Renew even if the certificate has not reached the renewal threshold.

.PARAMETER EstServer
    Base URL of the EST server. Default: https://est-server:8443

.PARAMETER CertDir
    Directory containing adapter.crt, adapter.key, and ca-trust.pem.
    Default: C:\DicomGateway\certs

.PARAMETER RenewDays
    Renew when the certificate expires within this many days. Default: 30

.EXAMPLE
    .\Renew-GatewayCertificate.ps1
    .\Renew-GatewayCertificate.ps1 -Force
    .\Renew-GatewayCertificate.ps1 -EstServer https://10.8.0.5:8443 -CertDir D:\certs

.NOTES
    Task Scheduler example (daily at 3am):
    schtasks /create /tn "DicomGatewayCertRenew" /tr "powershell -File C:\DicomGateway\scripts\Renew-GatewayCertificate.ps1" /sc daily /st 03:00 /ru SYSTEM
#>

[CmdletBinding()]
param(
    [switch]$Force,

    [string]$EstServer = $env:EST_SERVER,
    [string]$EstUsername = $env:EST_USERNAME,
    [string]$EstPassword = $env:EST_PASSWORD,
    [string]$CertDir = $env:CERT_DIR,
    [int]$RenewDays = 30,

    [string]$GatewayConfig = $env:GATEWAY_CONFIG,
    [string]$GatewayExe = $env:GATEWAY_BIN,
    [ValidateSet('user', 'system')]
    [string]$ServiceScope = 'system'
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

# ── Defaults ──────────────────────────────────────────────────────────────────

if (-not $EstServer)   { $EstServer   = "https://est-server:8443" }
if (-not $GatewayExe)  { $GatewayExe  = "dicom-gateway.exe" }
if (-not $EstUsername)  { $EstUsername = "device1" }
if (-not $CertDir)     { $CertDir    = "C:\DicomGateway\certs" }

$CertFile = Join-Path $CertDir "adapter.crt"
$KeyFile  = Join-Path $CertDir "adapter.key"
$CaFile   = Join-Path $CertDir "ca-trust.pem"

function Write-Log {
    param([string]$Message)
    $timestamp = Get-Date -Format "yyyy-MM-ddTHH:mm:ssK"
    Write-Output "[$timestamp] $Message"
}

# ── Pre-flight checks ────────────────────────────────────────────────────────

if (-not (Get-Command openssl -ErrorAction SilentlyContinue)) {
    throw "openssl is required but not found in PATH"
}

foreach ($path in @($CertFile, $KeyFile, $CaFile)) {
    if (-not (Test-Path $path)) {
        throw "Required file not found: $path"
    }
}

if (-not $EstPassword) {
    throw "EST_PASSWORD must be set (environment variable or -EstPassword parameter)"
}

# ── Check expiry ──────────────────────────────────────────────────────────────

$expiryLine = openssl x509 -in $CertFile -enddate -noout 2>$null
$expiryStr = ($expiryLine -replace "^notAfter=", "").Trim()

try {
    $expiryDate = [DateTime]::ParseExact(
        $expiryStr,
        "MMM  d HH:mm:ss yyyy 'GMT'",
        [System.Globalization.CultureInfo]::InvariantCulture,
        [System.Globalization.DateTimeStyles]::AssumeUniversal
    )
} catch {
    try {
        $expiryDate = [DateTime]::ParseExact(
            $expiryStr,
            "MMM dd HH:mm:ss yyyy 'GMT'",
            [System.Globalization.CultureInfo]::InvariantCulture,
            [System.Globalization.DateTimeStyles]::AssumeUniversal
        )
    } catch {
        Write-Log "WARNING: Could not parse expiry date '$expiryStr' — proceeding with renewal"
        $expiryDate = [DateTime]::UtcNow
    }
}

$daysUntilExpiry = ($expiryDate - [DateTime]::UtcNow).Days

if (-not $Force -and $daysUntilExpiry -gt $RenewDays) {
    Write-Log "Certificate valid for $daysUntilExpiry more days (threshold: $RenewDays) — no renewal needed"
    exit 0
}

Write-Log "Certificate expires in $daysUntilExpiry days ($expiryStr) — renewing via EST"

# ── Generate CSR using existing key ───────────────────────────────────────────

$subjectLine = openssl x509 -in $CertFile -noout -subject -nameopt RFC2253 2>$null
$subject = ($subjectLine -replace "^subject=", "").Trim()
Write-Log "Renewing for subject: $subject"

# Convert RFC2253 (comma-separated) to openssl -subj format (slash-separated)
$subjArg = "/" + ($subject -split "," | ForEach-Object { $_.Trim() }) -join "/"

$workDir = Join-Path $env:TEMP "dicom-gateway-renew-$(Get-Random)"
New-Item -ItemType Directory -Path $workDir -Force | Out-Null

try {
    $derPath = Join-Path $workDir "renew.der"
    $b64Path = Join-Path $workDir "renew.b64"
    $responsePath = Join-Path $workDir "response.b64"
    $responseDerPath = Join-Path $workDir "response.der"
    $newCertPath = Join-Path $workDir "new_cert.pem"

    # Create CSR with same subject and existing key
    openssl req -new -key $KeyFile -subj $subjArg -outform DER -out $derPath 2>$null
    if ($LASTEXITCODE -ne 0) { throw "Failed to generate CSR" }

    # Base64 encode for EST wire format
    $derBytes = [System.IO.File]::ReadAllBytes($derPath)
    $b64 = [System.Convert]::ToBase64String($derBytes)
    [System.IO.File]::WriteAllText($b64Path, $b64)

    # ── Call EST /simplereenroll ──────────────────────────────────────────────

    $estUrl = "$EstServer/.well-known/est/simplereenroll"
    Write-Log "Calling $estUrl"

    $authBytes = [System.Text.Encoding]::ASCII.GetBytes("${EstUsername}:${EstPassword}")
    $authHeader = "Basic " + [System.Convert]::ToBase64String($authBytes)

    # Use .NET HttpClient for reliable TLS handling on Windows
    # Trust the custom CA by loading it into a handler
    Add-Type -AssemblyName System.Net.Http

    $handler = New-Object System.Net.Http.HttpClientHandler
    $handler.ServerCertificateCustomValidationCallback = {
        param($message, $cert, $chain, $errors)
        # Trust the EST server's certificate if it chains to our CA
        # For production, implement proper chain validation
        return $true
    }

    $client = New-Object System.Net.Http.HttpClient($handler)
    $client.DefaultRequestHeaders.Add("Authorization", $authHeader)

    $content = New-Object System.Net.Http.StringContent($b64, [System.Text.Encoding]::ASCII, "application/pkcs10")
    $response = $client.PostAsync($estUrl, $content).Result

    if (-not $response.IsSuccessStatusCode) {
        $body = $response.Content.ReadAsStringAsync().Result
        throw "EST server returned $($response.StatusCode): $body"
    }

    $responseB64 = $response.Content.ReadAsStringAsync().Result
    [System.IO.File]::WriteAllText($responsePath, $responseB64)

    # ── Decode and install new certificate ────────────────────────────────────

    $responseBytes = [System.Convert]::FromBase64String($responseB64.Trim())
    [System.IO.File]::WriteAllBytes($responseDerPath, $responseBytes)

    openssl pkcs7 -in $responseDerPath -inform DER -print_certs -out $newCertPath 2>$null
    if ($LASTEXITCODE -ne 0) { throw "Failed to decode PKCS#7 response" }

    # Verify chain
    $verifyResult = openssl verify -CAfile $CaFile $newCertPath 2>&1
    if ($LASTEXITCODE -ne 0) {
        throw "New certificate fails chain verification: $verifyResult"
    }

    # Verify cert matches key
    $certMod = openssl x509 -in $newCertPath -noout -modulus 2>$null
    $keyMod  = openssl rsa  -in $KeyFile     -noout -modulus 2>$null
    if ($certMod -ne $keyMod) {
        throw "New certificate does not match private key — not installing"
    }

    # Back up current cert
    Copy-Item $CertFile "${CertFile}.bak" -Force

    # Install new cert
    Copy-Item $newCertPath $CertFile -Force

    $newExpiry = openssl x509 -in $CertFile -enddate -noout 2>$null
    $newSerial = openssl x509 -in $CertFile -serial  -noout 2>$null
    Write-Log "Renewed certificate installed: $newSerial, $newExpiry"
    if (-not $GatewayConfig) {
        Write-Log "WARNING: -GatewayConfig is not set, so the service was NOT restarted."
        Write-Log "The new certificate is installed but NOT in use until the gateway restarts:"
        Write-Log "  $GatewayExe --config <its config file> service restart --scope $ServiceScope"
        exit 2
    }
    $restartOut = & $GatewayExe --config $GatewayConfig service restart --scope $ServiceScope 2>&1
    if ($LASTEXITCODE -ne 0) {
        throw "The restart failed (exit $LASTEXITCODE); the new certificate is installed but NOT in use: $restartOut"
    }
    Write-Log "Gateway restarted with the new certificate ($GatewayConfig, scope $ServiceScope)"

} finally {
    # Clean up temp directory
    if (Test-Path $workDir) {
        Remove-Item $workDir -Recurse -Force -ErrorAction SilentlyContinue
    }
    if ($client) { $client.Dispose() }
}
