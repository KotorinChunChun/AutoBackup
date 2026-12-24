#requires -Version 7.0
<#
.SYNOPSIS
ブラウザ認証後、AutoBackup用の個人アカウント向けアプリをEntraに登録します。
.DESCRIPTION
Azure CLIと、指定テナントでアプリを登録できるアカウントが必要です。
クライアントシークレット・管理者同意は作成しません。
同名アプリがあれば構成を検査して再利用します。既存アプリは変更しません。
.EXAMPLE
pwsh -File .\dev\scripts\Register-OneDriveApp.ps1 -TenantId '登録先テナントのGUID'
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory)]
    [guid]$TenantId,

    [ValidateNotNullOrEmpty()]
    [string]$DisplayName = 'AutoBackup OneDrive Personal',

    [switch]$UseDeviceCode
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

if ($TenantId -eq [guid]::Empty) { throw '有効な登録先テナントIDを指定してください。' }
if (-not (Get-Command az -ErrorAction SilentlyContinue)) {
    throw 'Azure CLIが必要です。winget install --exact --id Microsoft.AzureCLI を実行し、新しいpwshを開いてください。'
}

function Invoke-AzJson {
    param([Parameter(Mandatory)][string[]]$Arguments)
    $json = & az @Arguments --only-show-errors --output json
    if ($LASTEXITCODE -ne 0) {
        throw "Azure CLIの操作に失敗しました: $($Arguments[0..([Math]::Min(2, $Arguments.Count - 1))] -join ' ')。上に表示されたエラーを確認してください。"
    }
    ($json -join "`n") | ConvertFrom-Json -AsHashtable
}

# プロセス内だけでブラウザ認証を選択。Azure CLIの永続設定は変更しない。
$previousBroker = $env:AZURE_CORE_ENABLE_BROKER_ON_WINDOWS
$previousExperience = $env:AZURE_CORE_LOGIN_EXPERIENCE_V2
$manifestPath = $null
try {
    $env:AZURE_CORE_ENABLE_BROKER_ON_WINDOWS = 'false'
    $env:AZURE_CORE_LOGIN_EXPERIENCE_V2 = 'off'
    $loginArgs = @('login', '--tenant', $TenantId.ToString(), '--allow-no-subscriptions', '--output', 'none')
    if ($UseDeviceCode) { $loginArgs += '--use-device-code' }
    Write-Host "登録先テナント: $TenantId"
    Write-Host 'ブラウザで、登録先テナントにアクセスできるアカウントへサインインしてください。'
    & az @loginArgs
    if ($LASTEXITCODE -ne 0) {
        throw 'サインインに失敗しました。テナントの存在・所属・アプリ登録権限を確認してください。'
    }
    $account = Invoke-AzJson -Arguments @('account', 'show')
    if ($account['tenantId'] -ne $TenantId.ToString()) {
        throw 'Azure CLIの接続先が指定テナントと異なるため、登録を中止しました。'
    }

    $graphId = '00000003-0000-0000-c000-000000000000'
    $filesReadWrite = '5c28f0bf-8a70-41f1-8ab2-9032436ddb65'
    # Microsoft Graph の公開された offline_access 委任スコープの識別子。
    $offlineScopeId = '7427e0e9-2fba-42fe-b0c0-848c9e6a8182'

    # 表示名の完全一致で検査。既存アプリを勝手に変更・削除しない。
    $escapedName = $DisplayName.Replace("'", "''")
    $apps = @(Invoke-AzJson -Arguments @('ad', 'app', 'list', '--all', '--filter', "displayName eq '$escapedName'"))
    if ($apps.Count -gt 1) {
        throw '同名アプリが複数あります。Entra管理センターで確認するか、-DisplayName に別名を指定してください。'
    }
    if ($apps.Count -eq 1) {
        $app = $apps[0]
        Write-Host '同名の既存アプリを検査します。'
    } else {
        $resourceAccess = @(@{
            resourceAppId = $graphId
            resourceAccess = @(
                @{ id = $filesReadWrite; type = 'Scope' }
                @{ id = $offlineScopeId; type = 'Scope' }
            )
        })
        $tempRoot = Join-Path $PSScriptRoot '../temp'
        $null = New-Item -ItemType Directory -Path $tempRoot -Force
        $manifestPath = Join-Path $tempRoot ("onedrive-permissions-{0}.json" -f [guid]::NewGuid())
        ConvertTo-Json -InputObject $resourceAccess -Depth 6 | Set-Content -LiteralPath $manifestPath -Encoding utf8NoBOM
        $app = Invoke-AzJson -Arguments @(
            'ad', 'app', 'create',
            '--display-name', $DisplayName,
            '--sign-in-audience', 'PersonalMicrosoftAccount',
            '--is-fallback-public-client', 'true',
            '--requested-access-token-version', '2',
            '--required-resource-accesses', "@$manifestPath"
        )
        Write-Host "アプリを登録しました。クライアントID: $($app['appId'])"
    }

    if ($app['signInAudience'] -ne 'PersonalMicrosoftAccount' -or $app['isFallbackPublicClient'] -ne $true) {
        throw '既存アプリの対象アカウントまたはパブリッククライアント設定が異なります。-DisplayName に別名を指定してください。'
    }
    $permissions = @($app['requiredResourceAccess'] | Where-Object { $_['resourceAppId'] -eq $graphId } |
        ForEach-Object { $_['resourceAccess'] } | Where-Object { $_['type'] -eq 'Scope' } |
        ForEach-Object { $_['id'] })
    if ($filesReadWrite -notin $permissions -or $offlineScopeId -notin $permissions) {
        throw '既存アプリに必要な委任権限がありません。-DisplayName に別名を指定してください。'
    }
    Write-Host ''
    Write-Host 'AutoBackupの「クライアントID」に次の値を入力してください。'
    Write-Host $app['appId'] -ForegroundColor Green
    Write-Host '続いてAutoBackupの「接続」で、アップロード先の個人用Microsoftアカウントにサインインしてください。'
    [pscustomobject]@{
        ClientId = $app['appId']
        ObjectId = $app['id']
        TenantId = $TenantId.ToString()
        DisplayName = $app['displayName']
    }
} finally {
    $env:AZURE_CORE_ENABLE_BROKER_ON_WINDOWS = $previousBroker
    $env:AZURE_CORE_LOGIN_EXPERIENCE_V2 = $previousExperience
    if ($manifestPath -and (Test-Path -LiteralPath $manifestPath)) {
        Remove-Item -LiteralPath $manifestPath -Force
    }
}
