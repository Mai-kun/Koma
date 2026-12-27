# Supply the unique filename of a disposable playing fixture, including its extension.
param([string]$title)
$ErrorActionPreference='Stop'
Add-Type -AssemblyName System.Runtime.WindowsRuntime
$cls=[Windows.Media.Control.GlobalSystemMediaTransportControlsSessionManager,Windows.Media.Control,ContentType=WindowsRuntime]
$props=[Windows.Media.Control.GlobalSystemMediaTransportControlsSessionMediaProperties,Windows.Media.Control,ContentType=WindowsRuntime]
$async=[System.WindowsRuntimeSystemExtensions].GetMethods()|Where-Object {$_.Name -eq "AsTask" -and $_.GetParameters().Length -eq 1 -and $_.GetParameters()[0].ParameterType.Name -eq 'IAsyncOperation' + [char]96 + '1'}|Select-Object -First 1
function Read-KomaOperation($op,$type) {
 $task=$async.MakeGenericMethod($type).Invoke($null,@($op))
 if (!$task.Wait(4000)) {throw 'Operation timed out'}
 $task.Result
}
$mgr=Read-KomaOperation ($cls::RequestAsync()) $cls
foreach($session in $mgr.GetSessions()) {
 if ($session.SourceAppUserModelId -notmatch 'Koma') { continue }
 $item=Read-KomaOperation ($session.TryGetMediaPropertiesAsync()) $props
 if ($item.Title -cne $title) { continue }
 'Matching Koma session'
 $session.GetPlaybackInfo().PlaybackStatus.ToString()
 if (!(Read-KomaOperation ($session.TryPauseAsync()) ([bool]))) {throw 'Pause rejected'}
 $until=[datetime]::UtcNow.AddSeconds(4)
 while ($session.GetPlaybackInfo().PlaybackStatus.ToString() -ne 'Paused') {
    if ([datetime]::UtcNow -gt $until) {throw 'Pause not observed'}
    Start-Sleep -Milliseconds 100
 }
 'Paused'
 if (!(Read-KomaOperation ($session.TryPlayAsync()) ([bool]))) {throw 'Play rejected'}
 $until=[datetime]::UtcNow.AddSeconds(4)
 while ($session.GetPlaybackInfo().PlaybackStatus.ToString() -ne 'Playing') {
    if ([datetime]::UtcNow -gt $until) {throw 'Play not observed'}
    Start-Sleep -Milliseconds 100
 }
 'Resumed'
 exit 0
}
throw 'No matching Koma session'
