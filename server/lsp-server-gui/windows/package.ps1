# Builds dist\Stable-Channels-setup.exe. Needs Rust, Perl and Inno Setup 6.
# PFX_BASE64 and PFX_PASSWORD sign it. Without them Windows warns about an unknown publisher.
# STEP=build only compiles and STEP=pack only does the rest, so no other project's build script runs beside the keys.
$ErrorActionPreference = 'Stop'
$here = $PSScriptRoot
Set-Location (Join-Path $here '..\..\..')
$target = 'x86_64-pc-windows-msvc'
$work = Join-Path ([IO.Path]::GetTempPath()) ([IO.Path]::GetRandomFileName())
New-Item -ItemType Directory $work, 'dist' -Force | Out-Null

# PowerShell itself goes on after a program that failed.
function Check($name) {
	if ($LASTEXITCODE -ne 0) { throw "$name ended with $LASTEXITCODE" }
}

function Sign($file) {
	if (-not $Env:PFX_BASE64) {
		Write-Warning "$file is not signed"
		return
	}
	$pfx = Join-Path $work 'code.pfx'
	[IO.File]::WriteAllBytes($pfx, [Convert]::FromBase64String($Env:PFX_BASE64))
	$tool = Get-ChildItem "${Env:ProgramFiles(x86)}\Windows Kits\10\bin\*\x64\signtool.exe" | Sort-Object FullName | Select-Object -Last 1
	try {
		& $tool.FullName sign /fd sha256 /f $pfx /p $Env:PFX_PASSWORD /tr http://timestamp.digicert.com /td sha256 $file
		Check signtool
	} finally {
		Remove-Item $pfx
	}
}

try {
	if ($Env:STEP -ne 'pack') {
		# Without this the program needs the Visual C++ runtime, which not every computer has.
		$Env:RUSTFLAGS = '-C target-feature=+crt-static'
		& cargo build --locked --release --package lsp-server-gui --target $target
		Check cargo
	}
	if ($Env:STEP -eq 'build') { return }
	$program = Join-Path $work 'Stable Channels.exe'
	Copy-Item "target\$target\release\lsp-server-gui.exe" $program
	if ([Text.Encoding]::ASCII.GetString([IO.File]::ReadAllBytes($program)) -match 'VCRUNTIME140\.dll') {
		throw 'The program needs the Visual C++ runtime'
	}
	Sign $program

	$webview = Join-Path $work 'webview.exe'
	Invoke-WebRequest 'https://go.microsoft.com/fwlink/p/?LinkId=2124703' -OutFile $webview
	$signed = Get-AuthenticodeSignature $webview
	if ($signed.Status -ne 'Valid' -or $signed.SignerCertificate.Subject -notmatch 'O=Microsoft Corporation') {
		throw 'The web view set-up program is not from Microsoft'
	}

	$version = (Select-String -Path "$here\..\Cargo.toml" -Pattern '^version = "(.*)"$' | Select-Object -First 1).Matches[0].Groups[1].Value
	& "${Env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe" /Qp "/DVersion=$version" "/DProgram=$program" "/DWebView=$webview" "/O$PWD\dist" "$here\installer.iss"
	Check ISCC
	Sign "$PWD\dist\Stable-Channels-setup.exe"
} finally {
	Remove-Item -Recurse -Force $work
}
