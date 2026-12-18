<#
  Runs the Vouch Compute uninstaller through its window, as a user does, with UI Automation (end-to-end suite, T-337).
  A silent uninstall always deletes everything; "Keep downloaded AI models and settings for a reinstall" is only on
  the uninstaller's page, so the keep path can only be tested here.
    uninstall-gui.ps1 -Uninstaller <path to uninstall.exe> [-Keep]
  Ticks the box when -Keep is given (and makes sure it is clear otherwise), then presses the page buttons until the
  uninstaller is gone. Message boxes (a leftover folder named for the user) are confirmed and printed.
#>
param([Parameter(Mandatory = $true)][string]$Uninstaller, [switch]$Keep)
$ErrorActionPreference = "Stop"
Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes
$AE = [System.Windows.Automation.AutomationElement]
$TS = [System.Windows.Automation.TreeScope]
$CT = [System.Windows.Automation.ControlType]

function Find-Windows {
  # the NSIS uninstaller relaunches itself from a temp folder (Un_A.exe / Au_.exe): find its windows by title
  $all = $AE::RootElement.FindAll($TS::Children, [System.Windows.Automation.Condition]::TrueCondition)
  @($all | Where-Object { $_.Current.Name -match 'Vouch Compute' -and $_.Current.ClassName -match '^#32770$' })
}
function Children($w, $type) {
  $c = New-Object System.Windows.Automation.PropertyCondition($AE::ControlTypeProperty, $type)
  @($w.FindAll($TS::Descendants, $c))
}

Start-Process -FilePath $Uninstaller | Out-Null
$deadline = (Get-Date).AddMinutes(4)
$seen = $false
$ticked = $false
$pressed = @()
while ((Get-Date) -lt $deadline) {
  Start-Sleep -Milliseconds 500
  $wins = Find-Windows
  if ($wins.Count -eq 0) {
    if ($seen) { break } else { continue }
  }
  $seen = $true
  foreach ($w in $wins) {
    $texts = (Children $w $CT::Text | ForEach-Object { $_.Current.Name }) -join " | "
    $boxes = Children $w $CT::CheckBox
    foreach ($b in $boxes) {
      $name = $b.Current.Name
      if ($name -match 'Keep downloaded AI models') {
        $tp = $b.GetCurrentPattern([System.Windows.Automation.TogglePattern]::Pattern)
        $on = $tp.Current.ToggleState -eq [System.Windows.Automation.ToggleState]::On
        if ($Keep -ne $on) { $tp.Toggle(); Write-Output "toggled: $name" }
        $ticked = $true
      }
    }
    $buttons = Children $w $CT::Button | Where-Object { $_.Current.IsEnabled }
    foreach ($want in @('Uninstall', 'Close', 'Finish', 'OK', 'Next >')) {
      $btn = $buttons | Where-Object { $_.Current.Name -replace '&', '' -eq $want } | Select-Object -First 1
      if ($btn) {
        if ($want -eq 'Uninstall' -and -not $ticked) { break } # the data choice must be made first
        if ($want -eq 'OK') { Write-Output "message: $texts" }
        $btn.GetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern).Invoke()
        $pressed += $want
        Start-Sleep -Milliseconds 700
        break
      }
    }
  }
}
Write-Output "pressed: $($pressed -join ', ')"
if (-not $seen) { Write-Output "the uninstaller window never appeared"; exit 3 }
if (-not $ticked) { Write-Output "no 'Keep downloaded AI models' box was found on the uninstall page"; exit 4 }
if ((Find-Windows).Count -gt 0) { Write-Output "the uninstaller window is still open"; exit 5 }
exit 0
