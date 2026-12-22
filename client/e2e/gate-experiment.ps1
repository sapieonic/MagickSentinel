$ErrorActionPreference = "Stop"
dotnet tool install wix --version 4.0.5 --tool-path "$env:RUNNER_TEMP\wix" | Out-Null
$k = [Diagnostics.FileVersionInfo]::GetVersionInfo("$env:windir\System32\kernel32.dll")
"kernel32 fixed file version $($k.FileVersionRaw), product $($k.ProductVersionRaw), language '$($k.Language)', string '$($k.FileVersion)'"
$cv = Get-ItemProperty "HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion"
"registry: CurrentBuildNumber=$($cv.CurrentBuildNumber) CurrentBuild=$($cv.CurrentBuild) major=$($cv.CurrentMajorVersionNumber)"
$search = @{
    ASIS     = 'Path="[System64Folder]" Depth="0"><FileSearch Id="SASIS" Name="kernel32.dll" MinVersion="10.0.18362.0" />'
    ANYVER   = 'Path="[System64Folder]" Depth="0"><FileSearch Id="SANYVER" Name="kernel32.dll" />'
    VER62    = 'Path="[System64Folder]" Depth="0"><FileSearch Id="SVER62" Name="kernel32.dll" MinVersion="6.2.0.0" />'
    VER10    = 'Path="[System64Folder]" Depth="0"><FileSearch Id="SVER10" Name="kernel32.dll" MinVersion="10.0.0.0" />'
    NODEPTH  = 'Path="[System64Folder]"><FileSearch Id="SNODEPTH" Name="kernel32.dll" MinVersion="10.0.18362.0" />'
    NTDLL    = 'Path="[System64Folder]" Depth="0"><FileSearch Id="SNTDLL" Name="ntdll.dll" MinVersion="10.0.18362.0" />'
    LITERAL  = 'Path="C:\Windows\System32" Depth="0"><FileSearch Id="SLITERAL" Name="kernel32.dll" MinVersion="10.0.18362.0" />'
}
$props = ($search.GetEnumerator() | ForEach-Object {
    "<Property Id=`"$($_.Key)`"><DirectorySearch Id=`"D$($_.Key)`" $($_.Value)</DirectorySearch></Property>" }) -join "`n"
$wxs = @"
<Wix xmlns="http://wixtoolset.org/schemas/v4/wxs">
  <Package Name="gate" Manufacturer="test" Version="1.0.0" UpgradeCode="0b0fd4d8-77a5-4d0e-9d0a-0d6d6ad7b0f1" Scope="perMachine" InstallerVersion="500">
    $props
    <Property Id="BUILD"><RegistrySearch Id="Build" Root="HKLM" Key="SOFTWARE\Microsoft\Windows NT\CurrentVersion" Name="CurrentBuildNumber" Type="raw" /></Property>
    <StandardDirectory Id="ProgramFiles64Folder"><Component Id="C" Guid="4e0e1f0b-7a0c-4c5e-9a3e-1b1b8a2f3c11"><RegistryValue Root="HKLM" Key="SOFTWARE\gate" Name="x" Value="1" KeyPath="yes"/></Component></StandardDirectory>
    <Feature Id="F"><ComponentRef Id="C"/></Feature>
  </Package>
</Wix>
"@
Set-Content "$env:RUNNER_TEMP\gate.wxs" $wxs
& "$env:RUNNER_TEMP\wix\wix.exe" build "$env:RUNNER_TEMP\gate.wxs" -arch x64 -o "$env:RUNNER_TEMP\gate.msi"
if ($LASTEXITCODE) { exit 1 }
# The real thing: AppSearch as msiexec runs it.
$log = "$env:RUNNER_TEMP\gate.log"
Start-Process msiexec "/i", "$env:RUNNER_TEMP\gate.msi", "/qn", "/l*v", $log -Wait
Get-Content $log | Select-String "AppSearch|PROPERTY CHANGE: Adding ($(($search.Keys + 'BUILD') -join '|')) |System64Folder =" | ForEach-Object { $_.Line }
Start-Process msiexec "/x", "$env:RUNNER_TEMP\gate.msi", "/qn" -Wait
# How a condition compares the registry's string with a number.
$wi = New-Object -ComObject WindowsInstaller.Installer
$session = $wi.OpenPackage("$env:RUNNER_TEMP\gate.msi", 1)
foreach ($build in "7601", "9600", "10240", "17763", "18361", "18362", "19045", "20348", "26100", "") {
    $session.Property("BUILD") = $build
    "BUILD='$build': BUILD >= 18362 is $($session.EvaluateCondition('BUILD >= 18362')), BUILD >= `"18362`" is $($session.EvaluateCondition('BUILD >= "18362"'))"
}
