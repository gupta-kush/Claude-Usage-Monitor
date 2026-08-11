# Phase 0 validation for Claude Enterprise Monthly Usage Monitor
#
# Validates that a Claude Enterprise Admin API key (sk-ant-api01-...) with the
# read:spend_limits scope can read per-member monthly spend limits and
# period-to-date spend — the data the taskbar monitor will display.
#
# Key resolution order:
#   1. Windows Credential Manager entry "ClaudeMonthlyMonitor" (recommended)
#   2. Environment variable CLAUDE_ENTERPRISE_ADMIN_KEY
#
# To store the key in Credential Manager (one time, paste when prompted):
#   .\phase0-validate.ps1 -StoreKey

param(
    [switch]$StoreKey
)

$ErrorActionPreference = "Stop"
$credTarget = "ClaudeMonthlyMonitor"

# --- Credential Manager helpers (no external module; uses CredRead/CredWrite via P/Invoke) ---
Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;
public class CredMan {
    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    public struct CREDENTIAL {
        public uint Flags; public uint Type; public string TargetName; public string Comment;
        public System.Runtime.InteropServices.ComTypes.FILETIME LastWritten;
        public uint CredentialBlobSize; public IntPtr CredentialBlob;
        public uint Persist; public uint AttributeCount; public IntPtr Attributes;
        public string TargetAlias; public string UserName;
    }
    [DllImport("advapi32", CharSet = CharSet.Unicode, SetLastError = true)]
    public static extern bool CredRead(string target, uint type, uint flags, out IntPtr credPtr);
    [DllImport("advapi32", CharSet = CharSet.Unicode, SetLastError = true)]
    public static extern bool CredWrite(ref CREDENTIAL cred, uint flags);
    [DllImport("advapi32", SetLastError = true)]
    public static extern void CredFree(IntPtr cred);

    public static string Read(string target) {
        IntPtr p;
        if (!CredRead(target, 1 /*GENERIC*/, 0, out p)) return null;
        try {
            CREDENTIAL c = (CREDENTIAL)Marshal.PtrToStructure(p, typeof(CREDENTIAL));
            if (c.CredentialBlobSize == 0) return null;
            return Marshal.PtrToStringUni(c.CredentialBlob, (int)(c.CredentialBlobSize / 2));
        } finally { CredFree(p); }
    }
    public static bool Write(string target, string secret) {
        CREDENTIAL c = new CREDENTIAL();
        c.Type = 1; /*GENERIC*/ c.TargetName = target; c.UserName = "claude-admin-key";
        c.Persist = 2; /*LOCAL_MACHINE*/
        byte[] bytes = System.Text.Encoding.Unicode.GetBytes(secret);
        c.CredentialBlobSize = (uint)bytes.Length;
        c.CredentialBlob = Marshal.AllocHGlobal(bytes.Length);
        Marshal.Copy(bytes, 0, c.CredentialBlob, bytes.Length);
        try { return CredWrite(ref c, 0); }
        finally { Marshal.FreeHGlobal(c.CredentialBlob); }
    }
}
"@

if ($StoreKey) {
    $secure = Read-Host "Paste your sk-ant-api01-... key" -AsSecureString
    $plain = [Runtime.InteropServices.Marshal]::PtrToStringUni(
        [Runtime.InteropServices.Marshal]::SecureStringToGlobalAllocUnicode($secure))
    if (-not $plain.StartsWith("sk-ant-api01-")) {
        Write-Warning "Key doesn't start with sk-ant-api01- (Enterprise keys use this prefix). Storing anyway."
    }
    if ([CredMan]::Write($credTarget, $plain)) {
        Write-Host "Stored in Credential Manager as '$credTarget'." -ForegroundColor Green
    } else {
        throw "Failed to write credential."
    }
    $plain = $null
    return
}

# --- Resolve key ---
$key = [CredMan]::Read($credTarget)
if (-not $key) { $key = $env:CLAUDE_ENTERPRISE_ADMIN_KEY }
if (-not $key) {
    Write-Host "No key found. Run:  .\phase0-validate.ps1 -StoreKey" -ForegroundColor Yellow
    Write-Host "Create the key at:  https://claude.ai/admin-settings/api-access"
    Write-Host "Required scope:     read:spend_limits   (optionally read:analytics)"
    return
}

$headers = @{ "x-api-key" = $key; "anthropic-version" = "2023-06-01" }

# --- 1. Spend Limits: effective limits + period-to-date spend per member ---
Write-Host "`n=== GET /v1/organizations/spend_limits/effective ===" -ForegroundColor Cyan
try {
    $rows = @()
    $url = "https://api.anthropic.com/v1/organizations/spend_limits/effective?limit=100"
    do {
        $resp = Invoke-RestMethod -Uri $url -Headers $headers -Method Get
        $rows += $resp.data
        $url = if ($resp.next_page) {
            "https://api.anthropic.com/v1/organizations/spend_limits/effective?limit=100&page=$($resp.next_page)"
        } else { $null }
    } while ($url)

    Write-Host "OK - $($rows.Count) member(s) returned.`n" -ForegroundColor Green
    $rows | ForEach-Object {
        $limit = if ($null -eq $_.amount) { "unlimited" }
                 elseif ($_.amount -eq "0") { "included-only" }
                 else { "{0:N2} {1}" -f ([decimal]$_.amount / 100), $_.currency }
        $spend = "{0:N2}" -f ([decimal]$_.period_to_date_spend / 100)
        $pct = if ($null -ne $_.amount -and [decimal]$_.amount -gt 0) {
            "{0:P1}" -f ([decimal]$_.period_to_date_spend / [decimal]$_.amount)
        } else { "-" }
        [pscustomobject]@{
            Member  = $_.actor.email_address
            Limit   = $limit
            Spent   = $spend
            Used    = $pct
            Source  = $_.source.type
            Period  = $_.period
        }
    } | Format-Table -AutoSize
} catch {
    Write-Host "FAILED: $($_.Exception.Message)" -ForegroundColor Red
    if ($_.ErrorDetails.Message) { Write-Host $_.ErrorDetails.Message }
}

# --- 2. Pending spend-limit increase requests (same scope) ---
Write-Host "=== GET /v1/organizations/spend_limit_increase_requests?status[]=pending ===" -ForegroundColor Cyan
try {
    $resp = Invoke-RestMethod -Headers $headers -Method Get -Uri `
        "https://api.anthropic.com/v1/organizations/spend_limit_increase_requests?status[]=pending&limit=50"
    Write-Host "OK - $($resp.data.Count) pending request(s).`n" -ForegroundColor Green
} catch {
    Write-Host "FAILED: $($_.Exception.Message)" -ForegroundColor Red
    if ($_.ErrorDetails.Message) { Write-Host $_.ErrorDetails.Message }
}

# --- 3. Optional: Analytics user cost report (needs read:analytics; skip errors) ---
Write-Host "=== GET /v1/organizations/analytics/user_cost_report (optional) ===" -ForegroundColor Cyan
try {
    $monthStart = (Get-Date -Day 1).ToUniversalTime().ToString("yyyy-MM-01T00:00:00Z")
    $resp = Invoke-RestMethod -Headers $headers -Method Get -Uri `
        "https://api.anthropic.com/v1/organizations/analytics/user_cost_report?starting_at=$monthStart&limit=100"
    Write-Host "OK - $($resp.data.Count) row(s). (read:analytics scope present)" -ForegroundColor Green
} catch {
    Write-Host "Not available (expected if key lacks read:analytics): $($_.Exception.Message)" -ForegroundColor DarkYellow
}

Write-Host "`nPhase 0 validation complete." -ForegroundColor Cyan
