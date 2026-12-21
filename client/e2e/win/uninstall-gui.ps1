<#
  Runs the Vouch Compute uninstaller through its window, as a user does (end-to-end suite, T-337).
  A silent uninstall always deletes everything; "Keep downloaded AI models and settings for a reinstall" is only on
  the uninstaller's page, so the keep path can only be tested here.
    uninstall-gui.ps1 -Uninstaller <path to uninstall.exe> [-Keep]
  Ticks the box when -Keep is given (and makes sure it is clear otherwise), presses Uninstall, then Close once the
  uninstaller is done. Message boxes (the app is still running, a leftover folder named for the user) are printed and
  confirmed.

  The window is driven with the Win32 message a mouse click sends to a control (BM_CLICK). Controls are found by window
  class, control id and button style, not by their text, which is in the Windows display language. UI Automation from
  Windows PowerShell cannot drive this window: it shows every NSIS control as a plain "Pane" (no check box, no button,
  no toggle or invoke pattern), which is why the earlier driver never found the box.
  Every step waits for the window to reach the next state (page shown, box ticked, page changed, uninstaller gone);
  nothing waits a fixed time.
#>
param([Parameter(Mandatory = $true)][string]$Uninstaller, [switch]$Keep, [int]$TimeoutSeconds = 240)
$ErrorActionPreference = "Stop"

Add-Type -TypeDefinition @'
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
using System.Text;
public static class VouchWin {
  delegate bool EnumProc(IntPtr h, IntPtr l);
  [DllImport("user32.dll")] static extern bool EnumWindows(EnumProc f, IntPtr l);
  [DllImport("user32.dll")] static extern bool EnumChildWindows(IntPtr p, EnumProc f, IntPtr l);
  [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetClassName(IntPtr h, StringBuilder s, int n);
  [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr h);
  [DllImport("user32.dll")] public static extern bool IsWindowEnabled(IntPtr h);
  [DllImport("user32.dll")] public static extern bool IsWindow(IntPtr h);
  [DllImport("user32.dll")] public static extern int GetDlgCtrlID(IntPtr h);
  [DllImport("user32.dll")] public static extern IntPtr GetParent(IntPtr h);
  [DllImport("user32.dll", EntryPoint = "GetWindowLongW")] public static extern int GetWindowLong(IntPtr h, int i);
  [DllImport("user32.dll")] static extern bool PostMessage(IntPtr h, uint m, IntPtr w, IntPtr l);
  [DllImport("user32.dll", CharSet = CharSet.Unicode)]
  static extern IntPtr SendMessageTimeout(IntPtr h, uint m, IntPtr w, StringBuilder l, uint f, uint t, out IntPtr r);
  [DllImport("user32.dll")]
  static extern IntPtr SendMessageTimeout(IntPtr h, uint m, IntPtr w, IntPtr l, uint f, uint t, out IntPtr r);
  public static string ClassOf(IntPtr h) { var s = new StringBuilder(256); GetClassName(h, s, 256); return s.ToString(); }
  public static uint PidOf(IntPtr h) { uint p; GetWindowThreadProcessId(h, out p); return p; }
  // WM_GETTEXTLENGTH and WM_GETTEXT, with a timeout (SMTO_ABORTIFHUNG): GetWindowText does not read another process's controls
  public static string TextOf(IntPtr h) {
    IntPtr n;
    if (SendMessageTimeout(h, 0x000E, IntPtr.Zero, IntPtr.Zero, 2, 2000, out n) == IntPtr.Zero) return "";
    var s = new StringBuilder(n.ToInt32() + 1);
    IntPtr r;
    SendMessageTimeout(h, 0x000D, (IntPtr)s.Capacity, s, 2, 2000, out r);
    return s.ToString();
  }
  // BM_GETCHECK: 1 ticked, 0 clear, -1 no answer
  public static int CheckOf(IntPtr h) {
    IntPtr r;
    if (SendMessageTimeout(h, 0x00F0, IntPtr.Zero, IntPtr.Zero, 2, 2000, out r) == IntPtr.Zero) return -1;
    return r.ToInt32();
  }
  // BM_CLICK, posted: pressing a button may open a message box, which would block a sent message
  public static bool Click(IntPtr h) { return PostMessage(h, 0x00F5, IntPtr.Zero, IntPtr.Zero); }
  public static IntPtr[] TopWindows() {
    var l = new List<IntPtr>();
    EnumWindows((h, x) => { l.Add(h); return true; }, IntPtr.Zero);
    return l.ToArray();
  }
  public static IntPtr[] Descendants(IntPtr p) {
    var l = new List<IntPtr>();
    EnumChildWindows(p, (h, x) => { l.Add(h); return true; }, IntPtr.Zero);
    return l.ToArray();
  }
}
'@

$installDir = (Split-Path -Parent $Uninstaller).TrimEnd('\')
$BS_TYPEMASK = 0xF
$CHECKBOX_STYLES = @(2, 3) # BS_CHECKBOX, BS_AUTOCHECKBOX

# Straight to stdout: output written inside a function whose result is assigned would be lost on `exit`.
function Say([string]$s) { [Console]::Out.WriteLine($s) }
function Uninstaller-Pids {
  # NSIS copies the uninstaller to a temp folder (~nsuN.tmp\Un.exe; Un_A.exe or Au_.exe in older versions) and runs
  # the copy with _?=<install folder>: recognised by that argument, never by name
  @(Get-CimInstance Win32_Process | Where-Object {
      $_.ProcessId -ne $PID -and (($_.ExecutablePath -and $_.ExecutablePath -ieq $Uninstaller) -or
      ($_.CommandLine -and $_.CommandLine.IndexOf("_?=$installDir", [StringComparison]::OrdinalIgnoreCase) -ge 0))
    } | ForEach-Object { [uint32]$_.ProcessId })
}
function Uninstaller-Windows($pids) {
  @([VouchWin]::TopWindows() | Where-Object {
      $pids -contains [VouchWin]::PidOf($_) -and [VouchWin]::IsWindowVisible($_) -and [VouchWin]::ClassOf($_) -eq '#32770'
    })
}
function Children-Of($w) { @([VouchWin]::Descendants($w) | Where-Object { [VouchWin]::GetParent($_) -eq $w }) }
# The NSIS main window holds the current page in a child dialog (#32770); a message box has none.
function Page-Of($w) { Children-Of $w | Where-Object { [VouchWin]::ClassOf($_) -eq '#32770' } | Select-Object -First 1 }
function Control($parent, [int]$id) { Children-Of $parent | Where-Object { [VouchWin]::GetDlgCtrlID($_) -eq $id } | Select-Object -First 1 }
function CheckBoxes($page) {
  @(Children-Of $page | Where-Object {
      [VouchWin]::ClassOf($_) -eq 'Button' -and [VouchWin]::IsWindowVisible($_) -and
      $CHECKBOX_STYLES -contains ([VouchWin]::GetWindowLong($_, -16) -band $BS_TYPEMASK)
    })
}
function Dump-Windows {
  foreach ($w in (Uninstaller-Windows (Uninstaller-Pids))) {
    Say "window [$([VouchWin]::TextOf($w))]"
    foreach ($c in [VouchWin]::Descendants($w)) {
      Say ("  {0} id={1} style=0x{2:X} enabled={3} visible={4} [{5}]" -f [VouchWin]::ClassOf($c), [VouchWin]::GetDlgCtrlID($c),
        [VouchWin]::GetWindowLong($c, -16), [VouchWin]::IsWindowEnabled($c), [VouchWin]::IsWindowVisible($c), [VouchWin]::TextOf($c))
    }
  }
}
function Fail([int]$code, [string]$why) {
  Say "pressed: $($script:pressed -join ', ')"
  Say $why
  Dump-Windows
  exit $code
}
# Polls $cond until it returns something, at most $seconds (and never past the overall deadline).
function Wait-Until([string]$what, [scriptblock]$cond, [int]$seconds = 60) {
  $left = [Math]::Max(1, ($script:deadline - (Get-Date)).TotalSeconds)
  $end = (Get-Date).AddSeconds([Math]::Min($seconds, $left))
  while ((Get-Date) -lt $end) {
    $v = & $cond
    if ($v) { return $v }
    Start-Sleep -Milliseconds 200 # polling interval
  }
  Fail 6 "timed out waiting for $what"
}

$script:deadline = (Get-Date).AddSeconds($TimeoutSeconds)
$script:pressed = @()
Start-Process -FilePath $Uninstaller | Out-Null

# 1. the confirm page, with its data check box (a message box may come first: none is expected before the page)
$found = Wait-Until "the uninstall page with its data check box" {
  foreach ($w in (Uninstaller-Windows (Uninstaller-Pids))) {
    $page = Page-Of $w
    if ($page) { $b = CheckBoxes $page | Select-Object -First 1; if ($b) { return , @($w, $b) } }
  }
} 90
$main, $box = $found
$label = [VouchWin]::TextOf($box)
Say "check box: $label"
if ($label -notmatch 'Keep downloaded AI models') {
  # another label means another meaning (the reinstall step's box deletes when ticked): never guess
  Fail 4 "no 'Keep downloaded AI models' box was found on the uninstall page"
}

# 2. the data choice: ticked for keep, clear otherwise
$want = if ($Keep) { 1 } else { 0 }
if ([VouchWin]::CheckOf($box) -ne $want) {
  [VouchWin]::Click($box) | Out-Null
  $script:pressed += 'check box'
}
Wait-Until "the check box to read $want" { [VouchWin]::CheckOf($box) -eq $want } 15 | Out-Null
Say "check box state: $([VouchWin]::CheckOf($box))"

# 3. Uninstall (the page's Next button, control id 1), then wait for the page to go
$next = Wait-Until "the Uninstall button to be enabled" { $b = Control $main 1; if ($b -and [VouchWin]::IsWindowEnabled($b)) { $b } } 15
[VouchWin]::Click($next) | Out-Null
$script:pressed += 'Uninstall'
Wait-Until "the uninstall page to close" { -not [VouchWin]::IsWindow($box) -or -not [VouchWin]::IsWindowVisible($box) } 30 | Out-Null

# 4. until the uninstaller has exited: confirm message boxes, press Close once the work is done
$closed = $false
while ($true) {
  $pids = Uninstaller-Pids
  if ($pids.Count -eq 0) { break }
  if ((Get-Date) -gt $script:deadline) { Fail 5 "the uninstaller window is still open" }
  foreach ($w in (Uninstaller-Windows $pids)) {
    if ($w -eq $main) {
      # the progress page: control id 1 becomes an enabled Close button when the uninstall has finished
      $b = Control $main 1
      if (-not $closed -and $b -and [VouchWin]::IsWindowEnabled($b) -and [VouchWin]::IsWindowVisible($b)) {
        [VouchWin]::Click($b) | Out-Null
        $script:pressed += 'Close'
        $closed = $true
      }
    } elseif (-not (Page-Of $w)) {
      # a message box: OK is IDOK (1); with OK and Cancel, OK goes on (Tauri's "close the app" prompt)
      $ok = Control $w 1
      if (-not $ok) { $ok = Control $w 2 }
      if ($ok -and [VouchWin]::IsWindowEnabled($ok)) {
        $text = @(Children-Of $w | Where-Object { [VouchWin]::ClassOf($_) -eq 'Static' } | ForEach-Object { [VouchWin]::TextOf($_) } | Where-Object { $_ }) -join ' | '
        Say "message: $text"
        [VouchWin]::Click($ok) | Out-Null
        $script:pressed += 'OK'
        Wait-Until "the message box to close" { -not [VouchWin]::IsWindow($w) } 30 | Out-Null
      }
    }
  }
  Start-Sleep -Milliseconds 200 # polling interval
}
Say "pressed: $($script:pressed -join ', ')"
exit 0
