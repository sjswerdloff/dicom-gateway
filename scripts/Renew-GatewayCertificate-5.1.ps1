<#
.SYNOPSIS
    EST certificate renewal for dicom-gateway (formerly dicom-broker) on Windows (PowerShell 5.1+).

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

    This script uses Invoke-WebRequest and is compatible with Windows
    PowerShell 5.1 (pre-installed on Windows 10/Server 2016+).

.PARAMETER Force
    Renew even if the certificate has not reached the renewal threshold.

.PARAMETER EstServer
    Base URL of the EST server. Default: https://est-server:8443

.PARAMETER CertDir
    Directory containing adapter.crt, adapter.key, and ca-trust.pem.
    Default: C:\DicomGateway\certs

.PARAMETER RenewDays
    Renew when the certificate expires within this many days. Default: 30

.PARAMETER SkipCertificateCheck
    Skip TLS verification for the EST server connection. Use only for
    initial bootstrap when the EST server's cert is not yet trusted.

.EXAMPLE
    .\Renew-GatewayCertificate-5.1.ps1
    .\Renew-GatewayCertificate-5.1.ps1 -Force
    .\Renew-GatewayCertificate-5.1.ps1 -EstServer https://10.8.0.5:8443 -SkipCertificateCheck

.NOTES
    Requires: openssl in PATH
    Compatible: Windows PowerShell 5.1, PowerShell 7+

    Task Scheduler example (daily at 3am):
    schtasks /create /tn "DicomGatewayCertRenew" /tr "powershell -ExecutionPolicy Bypass -File C:\DicomGateway\scripts\Renew-GatewayCertificate-5.1.ps1" /sc daily /st 03:00 /ru SYSTEM
#>

[CmdletBinding()]
param(
    [switch]$Force,
    [switch]$SkipCertificateCheck,

    [string]$EstServer  = $env:EST_SERVER,
    [string]$EstUsername = $env:EST_USERNAME,
    [string]$EstPassword = $env:EST_PASSWORD,
    [string]$CertDir    = $env:CERT_DIR,
    [int]$RenewDays     = 30,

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

$expiryLine = & openssl x509 -in $CertFile -enddate -noout 2>$null
$expiryStr = ($expiryLine -replace "^notAfter=", "").Trim()

$expiryDate = $null
# OpenSSL date formats vary: "May  4 11:15:05 2027 GMT" or "May 04 11:15:05 2027 GMT"
$formats = @(
    "MMM  d HH:mm:ss yyyy 'GMT'",
    "MMM dd HH:mm:ss yyyy 'GMT'",
    "MMM  d HH:mm:ss yyyy 'UTC'",
    "MMM dd HH:mm:ss yyyy 'UTC'"
)
foreach ($fmt in $formats) {
    try {
        $expiryDate = [DateTime]::ParseExact(
            $expiryStr, $fmt,
            [System.Globalization.CultureInfo]::InvariantCulture,
            [System.Globalization.DateTimeStyles]::AssumeUniversal
        )
        break
    } catch { }
}

if (-not $expiryDate) {
    Write-Log "WARNING: Could not parse expiry date '$expiryStr' — proceeding with renewal"
    $expiryDate = [DateTime]::UtcNow
}

$daysUntilExpiry = ($expiryDate.ToUniversalTime() - [DateTime]::UtcNow).Days

if (-not $Force -and $daysUntilExpiry -gt $RenewDays) {
    Write-Log "Certificate valid for $daysUntilExpiry more days (threshold: $RenewDays) — no renewal needed"
    exit 0
}

Write-Log "Certificate expires in $daysUntilExpiry days ($expiryStr) — renewing via EST"

# ── Generate CSR using existing key ───────────────────────────────────────────

$subjectLine = & openssl x509 -in $CertFile -noout -subject -nameopt RFC2253 2>$null
$subject = ($subjectLine -replace "^subject=", "").Trim()
Write-Log "Renewing for subject: $subject"

# Convert RFC2253 (comma-separated) to openssl -subj format (slash-separated)
$parts = $subject -split "," | ForEach-Object { $_.Trim() }
$subjArg = "/" + ($parts -join "/")

$workDir = Join-Path $env:TEMP "dicom-gateway-renew-$([System.IO.Path]::GetRandomFileName())"
New-Item -ItemType Directory -Path $workDir -Force | Out-Null

try {
    $derPath       = Join-Path $workDir "renew.der"
    $responsePath  = Join-Path $workDir "response.txt"
    $responseDer   = Join-Path $workDir "response.der"
    $newCertPath   = Join-Path $workDir "new_cert.pem"

    # Create CSR with same subject and existing key
    & openssl req -new -key $KeyFile -subj $subjArg -outform DER -out $derPath 2>$null
    if ($LASTEXITCODE -ne 0) { throw "Failed to generate CSR" }

    # Base64 encode for EST wire format
    $derBytes = [System.IO.File]::ReadAllBytes($derPath)
    $b64Body = [System.Convert]::ToBase64String($derBytes)

    # ── Call EST /simplereenroll ──────────────────────────────────────────────

    $estUrl = "$EstServer/.well-known/est/simplereenroll"
    Write-Log "Calling $estUrl"

    # Build Basic auth header
    $authPair = "${EstUsername}:${EstPassword}"
    $authBytes = [System.Text.Encoding]::ASCII.GetBytes($authPair)
    $authB64 = [System.Convert]::ToBase64String($authBytes)

    $headers = @{
        "Authorization" = "Basic $authB64"
        "Content-Type"  = "application/pkcs10"
    }

    # Handle TLS certificate validation
    if ($SkipCertificateCheck) {
        if ($PSVersionTable.PSVersion.Major -ge 7) {
            # PowerShell 7+ supports -SkipCertificateCheck natively
            $invokeParams = @{ SkipCertificateCheck = $true }
        } else {
            # PowerShell 5.1: override ServicePointManager callback
            Add-Type @"
using System.Net;
using System.Net.Security;
using System.Security.Cryptography.X509Certificates;
public class TrustAllCerts {
    public static void SetCallback() {
        ServicePointManager.ServerCertificateValidationCallback =
            delegate { return true; };
    }
    public static void ResetCallback() {
        ServicePointManager.ServerCertificateValidationCallback = null;
    }
}
"@
            [TrustAllCerts]::SetCallback()
            $invokeParams = @{}
        }
    } else {
        $invokeParams = @{}
    }

    # Force TLS 1.2+ (PowerShell 5.1 defaults to older protocols)
    [System.Net.ServicePointManager]::SecurityProtocol =
        [System.Net.SecurityProtocolType]::Tls12 -bor
        [System.Net.SecurityProtocolType]::Tls13

    try {
        $response = Invoke-WebRequest `
            -Uri $estUrl `
            -Method POST `
            -Headers $headers `
            -Body $b64Body `
            -UseBasicParsing `
            @invokeParams
    } catch {
        $statusCode = $null
        if ($_.Exception.Response) {
            $statusCode = [int]$_.Exception.Response.StatusCode
        }
        throw "EST renewal failed (HTTP $statusCode): $($_.Exception.Message)"
    } finally {
        # Reset certificate callback if we overrode it
        if ($SkipCertificateCheck -and $PSVersionTable.PSVersion.Major -lt 7) {
            [TrustAllCerts]::ResetCallback()
        }
    }

    if ($response.StatusCode -ne 200) {
        throw "EST server returned HTTP $($response.StatusCode)"
    }

    $responseB64 = $response.Content
    [System.IO.File]::WriteAllText($responsePath, $responseB64)

    # ── Decode and install new certificate ────────────────────────────────────

    $responseBytes = [System.Convert]::FromBase64String($responseB64.Trim())
    [System.IO.File]::WriteAllBytes($responseDer, $responseBytes)

    & openssl pkcs7 -in $responseDer -inform DER -print_certs -out $newCertPath 2>$null
    if ($LASTEXITCODE -ne 0) { throw "Failed to decode PKCS#7 response" }

    # Verify chain
    $verifyOutput = & openssl verify -CAfile $CaFile $newCertPath 2>&1
    if ($LASTEXITCODE -ne 0) {
        throw "New certificate fails chain verification: $verifyOutput"
    }

    # Verify cert matches key
    $certMod = & openssl x509 -in $newCertPath -noout -modulus 2>$null
    $keyMod  = & openssl rsa  -in $KeyFile     -noout -modulus 2>$null
    if ($certMod -ne $keyMod) {
        throw "New certificate does not match private key — not installing"
    }

    # Back up current cert
    Copy-Item $CertFile "${CertFile}.bak" -Force

    # Install new cert
    Copy-Item $newCertPath $CertFile -Force

    $newExpiry = & openssl x509 -in $CertFile -enddate -noout 2>$null
    $newSerial = & openssl x509 -in $CertFile -serial  -noout 2>$null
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
    if (Test-Path $workDir) {
        Remove-Item $workDir -Recurse -Force -ErrorAction SilentlyContinue
    }
}
