# script/build.sh from PowerShell: script\build.ps1 windows
# `git --exec-path` is <Git>/<ucrt64|mingw64>/libexec/git-core on every edition of Git for Windows.
$bash = Join-Path (& git --exec-path) '..\..\..\bin\bash.exe'
& $bash "$PSScriptRoot/build.sh" @args
exit $LASTEXITCODE
