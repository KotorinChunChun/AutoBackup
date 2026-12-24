#requires -Version 7.0
#requires -RunAsAdministrator
param([Parameter(Mandatory)][string]$CertificatePath, [Parameter(Mandatory)][string]$Thumbprint)
$ErrorActionPreference = 'Stop'
$certificate = Get-PfxCertificate -FilePath $CertificatePath
if ($certificate.Thumbprint -ne $Thumbprint -or $certificate.Subject -ne 'CN=AutoBackup.Local') {
    throw 'AutoBackup専用署名証明書の照合に失敗しました。'
}
# ルートCAには追加しない。アプリ署名者だけを信頼する。
Import-Certificate -FilePath $CertificatePath -CertStoreLocation Cert:/LocalMachine/TrustedPeople | Out-Null
