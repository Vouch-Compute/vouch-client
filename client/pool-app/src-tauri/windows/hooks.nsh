; Vouch Compute installer hooks (NSIS, per-user install). UTF-8 with a byte order mark: makensis reads an included
; file without one in the system code page, and the messages at the end are in 12 languages.
;
; The app starts two helper processes: the agent (pool-core.exe) and, while a job runs, the sandboxed job runner
; (pool-runner.exe, which loads the runtime DLLs under backends\). Tauri's own "is the app running" check covers only
; the main program and runs after these hooks, so the hooks stop everything that runs from $INSTDIR first, in order:
;   1. the app (Tauri's own check and prompt). It is the only thing that starts the agent: there is no watchdog, and
;      the login item (HKCU Run key) starts the app, not the agent.
;   2. the agent and the runner, then wait until none of their files is in use any more (about 15 s at most).
; A file counts as in use while it cannot be opened for writing, which is exactly what keeps the uninstaller from
; deleting it and the installer from replacing it.
;
; Why 0.2.0 left the agent running (T-257): the helpers were stopped with
;   taskkill /F /T /IM pool-core.exe /FI "USERNAME eq $%USERNAME%"
; but NSIS expands $%NAME% when the installer is built, so the filter named the build machine's user and never
; matched. That taskkill form (/T with a USERNAME filter) also takes over a minute per call when run by the
; installer. The hooks now find the processes by their files in $INSTDIR (Windows Restart Manager, as Tauri's own
; check does) and fall back to taskkill by image name in this logon session, read at run time. No $%NAME% here.

;
; What an uninstall removes (T-330). A real uninstall (Settings > Apps, or the app's own "Uninstall Vouch Compute")
; removes everything by default: the install folder, the login item (Tauri deletes the HKCU Run value; the hooks also
; delete its StartupApproved entry), the job sandbox's AppContainer profile, this device's registration on the account
; (a `self_revoke` signed by the device key) and its keys (TPM and sealed files), and the data folders
; ($LOCALAPPDATA\${BUNDLEID}: settings, sign-in token, downloaded models, logs, the window's storage; $APPDATA\${BUNDLEID}).
; The one choice offered is to keep the downloaded models and the settings for a later reinstall; the device is
; removed and its keys deleted either way. The uninstall step of a reinstall (the installer's "uninstall first",
; which runs the uninstaller from $INSTDIR) and an update keep everything, unless the user asks otherwise.
;
; Tauri's uninstall page has one checkbox, "Delete the application data", unticked. Its label is the language string
; deleteAppData, which windows/English.nsh (customLanguageFiles) sets to $VouchDataLabel, so the hooks choose the text
; at run time, in the Windows display language (un.VouchGuiInit):
;   real uninstall:     "Keep downloaded AI models and settings for a reinstall"  (ticked = keep; unticked = delete)
;   reinstall's step:   "Also delete the app data and the device key"             (ticked = delete, as Tauri's)
; NSIS_HOOK_PREUNINSTALL then sets $DeleteAppDataCheckboxState to what Tauri's own deletion should do. A silent or
; passive uninstall shows no page and deletes everything.

!include LogicLib.nsh

; The Windows display language (primary language id), for the messages at the end.
Var VouchLang
; The text of the uninstall page's data checkbox (see above).
Var VouchDataLabel
!define MUI_CUSTOMFUNCTION_UNGUIINIT un.VouchGuiInit

!define /ifndef VOUCH_STOP_TRIES 48 ; 250 ms apart, plus a stop attempt every 4th try: about 15 s in all

!macro VOUCH_SET_LANG
  System::Call 'kernel32::GetUserDefaultUILanguage() i .s'
  Pop $VouchLang
  IntOp $VouchLang $VouchLang & 0x3FF
!macroend

; Show the message in $R6 in the user's language, right to left in Arabic. $0 <- the button pressed (IDOK 1,
; IDCANCEL 2, IDRETRY 4). A silent run shows nothing and answers `default`.
!macro VOUCH_MESSAGE flags default
  ${If} ${Silent}
    StrCpy $0 ${default}
  ${Else}
    StrCpy $1 ${flags}
    ${If} $VouchLang = 1
      IntOp $1 $1 | 0x180000 ; MB_RIGHT | MB_RTLREADING
    ${EndIf}
    IntOp $1 $1 | 0x10000 ; MB_SETFOREGROUND
    System::Call 'user32::MessageBoxW(p $HWNDPARENT, w R6, w "${PRODUCTNAME}", i r1) i .r0'
  ${EndIf}
!macroend

; $R5 <- how many of the files that the app, the agent and the runner keep open are still in use.
!macro VOUCH_IN_USE_FILE file
  ${If} ${FileExists} "${file}"
    ClearErrors
    FileOpen $R9 "${file}" a
    ${If} ${Errors}
      IntOp $R5 $R5 + 1
    ${Else}
      FileClose $R9
    ${EndIf}
  ${EndIf}
!macroend
!macro VOUCH_COUNT_IN_USE
  StrCpy $R5 0
  !insertmacro VOUCH_IN_USE_FILE "$INSTDIR\${MAINBINARYNAME}.exe"
  !insertmacro VOUCH_IN_USE_FILE "$INSTDIR\pool-core.exe"
  !insertmacro VOUCH_IN_USE_FILE "$INSTDIR\pool-runner.exe"
  !insertmacro VOUCH_IN_USE_FILE "$INSTDIR\backends\ort-directml\onnxruntime.dll"
  !insertmacro VOUCH_IN_USE_FILE "$INSTDIR\backends\ort-directml\DirectML.dll"
!macroend

; Stop the agent and the runner and wait until their files are free. $R5 <- files still in use (0 when done).
; Every 4th try (once a second): the Windows Restart Manager stops the processes that run from or load these files in
; $INSTDIR, and from the second round on, taskkill also stops pool-core.exe and pool-runner.exe by name in this logon
; session (the agent runs once per user), in case the Restart Manager is not available or refuses.
!macro VOUCH_STOP_HELPERS
  System::Call 'kernel32::GetCurrentProcessId() i .r1'
  StrCpy $R7 ""
  System::Call 'kernel32::ProcessIdToSessionId(i r1, *i .r2) i .r0'
  ${If} $0 <> 0
    StrCpy $R7 $2
  ${EndIf}
  StrCpy $R8 0
  ${Do}
    !insertmacro VOUCH_COUNT_IN_USE
    ${If} $R5 = 0
    ${OrIf} $R8 >= ${VOUCH_STOP_TRIES}
      ${ExitDo}
    ${EndIf}
    IntOp $R6 $R8 % 4
    ${If} $R6 = 0
      !insertmacro RestartManager_StartSession $R4
      ${If} $R4 != ""
        !insertmacro RestartManager_RegisterFile $R4 "$INSTDIR\pool-core.exe"
        !insertmacro RestartManager_RegisterFile $R4 "$INSTDIR\pool-runner.exe"
        !insertmacro RestartManager_RegisterFile $R4 "$INSTDIR\backends\ort-directml\onnxruntime.dll"
        !insertmacro RestartManager_RegisterFile $R4 "$INSTDIR\backends\ort-directml\DirectML.dll"
        !insertmacro RestartManager_Shutdown $R4
        !insertmacro RestartManager_EndSession $R4
      ${EndIf}
      ${If} $R8 > 0
      ${AndIf} $R7 != ""
        nsExec::Exec 'taskkill /F /IM pool-core.exe /FI "SESSION eq $R7"'
        Pop $0
        nsExec::Exec 'taskkill /F /IM pool-runner.exe /FI "SESSION eq $R7"'
        Pop $0
      ${EndIf}
    ${EndIf}
    Sleep 250
    IntOp $R8 $R8 + 1
  ${Loop}
!macroend

; 1. the app (prompts like Tauri's own check; cancelling aborts), 2. the helpers. $R5 <- files still in use.
!macro VOUCH_STOP_ALL
  !insertmacro CheckIfAppIsRunning "$INSTDIR\${MAINBINARYNAME}.exe" "${PRODUCTNAME}"
  !insertmacro VOUCH_STOP_HELPERS
!macroend

!macro VOUCH_SAVE_REGISTERS
  Push $R4
  Push $R5
  Push $R6
  Push $R7
  Push $R8
  Push $R9
!macroend
!macro VOUCH_RESTORE_REGISTERS
  Pop $R9
  Pop $R8
  Pop $R7
  Pop $R6
  Pop $R5
  Pop $R4
!macroend

!macro NSIS_HOOK_PREINSTALL
  !insertmacro VOUCH_SAVE_REGISTERS
  !insertmacro VOUCH_SET_LANG
  !insertmacro VOUCH_STOP_ALL
  ; a file still in use cannot be replaced: say so and let the user retry; never install over a running agent
  ${DoWhile} $R5 > 0
    !insertmacro VOUCH_TEXT_stillRunning $R6
    !insertmacro VOUCH_MESSAGE 0x35 2 ; MB_RETRYCANCEL | MB_ICONEXCLAMATION; a silent run cancels
    ${If} $0 <> 4
      SetErrorLevel 2
      Abort "$R6"
    ${EndIf}
    !insertmacro VOUCH_STOP_HELPERS
  ${Loop}
  !insertmacro VOUCH_RESTORE_REGISTERS
!macroend

!macro NSIS_HOOK_PREUNINSTALL
  !insertmacro VOUCH_SAVE_REGISTERS
  !insertmacro VOUCH_SET_LANG
  !insertmacro VOUCH_STOP_ALL
  ; Not in an update. `pool-core uninstall-cleanup` always removes the job sandbox's Windows profile; with a data choice
  ; it first removes this device from the account (signed self_revoke, at most 5 s, never fails the uninstall), then
  ; deletes its keys (TPM and sealed files). It runs pool-core.exe once more, so wait again until it is gone before the
  ; files are deleted. Its lines go to the uninstaller's details.
  ${If} $UpdateMode <> 1
    ${If} $EXEDIR == $INSTDIR
      ; the uninstall step of a reinstall: the box reads "Also delete the app data and the device key"
      ${If} $DeleteAppDataCheckboxState = 1
        nsExec::ExecToLog '"$INSTDIR\pool-core.exe" uninstall-cleanup --delete-data'
      ${Else}
        nsExec::ExecToLog '"$INSTDIR\pool-core.exe" uninstall-cleanup'
      ${EndIf}
    ${ElseIf} $DeleteAppDataCheckboxState = 1
      ; a real uninstall, "Keep downloaded AI models and settings" ticked: the data folders stay (Tauri keeps them)
      nsExec::ExecToLog '"$INSTDIR\pool-core.exe" uninstall-cleanup --keep-data'
      StrCpy $DeleteAppDataCheckboxState 0
    ${Else}
      ; a real uninstall: everything goes (Tauri deletes the data folders after this hook)
      nsExec::ExecToLog '"$INSTDIR\pool-core.exe" uninstall-cleanup --delete-data'
      StrCpy $DeleteAppDataCheckboxState 1
    ${EndIf}
    Pop $0
    !insertmacro VOUCH_STOP_HELPERS
  ${EndIf}
  ; files still in use now are dealt with after Tauri's deletion (NSIS_HOOK_POSTUNINSTALL), never reported as removed
  !insertmacro VOUCH_RESTORE_REGISTERS
!macroend

; A folder Tauri's deletion could not remove: the window's WebView2 processes may still hold files in the data
; folder for a moment after the app closed, so retry for about 5 s, then delete what is left at the next restart
; (when Windows allows it). $R3 <- the folder appended (one per line); $R2 <- 1 when nothing could be scheduled.
!macro VOUCH_REMOVE_LEFTOVER dir
  StrCpy $R8 0
  ${Do}
    ${IfNot} ${FileExists} "${dir}\*.*"
    ${OrIf} $R8 >= 20
      ${ExitDo}
    ${EndIf}
    Sleep 250
    RMDir /r "${dir}"
    IntOp $R8 $R8 + 1
  ${Loop}
  ${If} ${FileExists} "${dir}\*.*"
    ClearErrors
    RMDir /r /REBOOTOK "${dir}"
    ${If} ${Errors}
      StrCpy $R2 1
    ${EndIf}
    ${If} $R3 == ""
      StrCpy $R3 "${dir}"
    ${Else}
      StrCpy $R3 "$R3$\r$\n${dir}"
    ${EndIf}
  ${EndIf}
!macroend

; After Tauri's own deletion. Anything of the app's still in $INSTDIR was in use: delete it at the next restart when
; Windows allows that (it needs administrator rights, which a per-user uninstall usually does not have), and tell the
; user either way, with the folder to delete. The exit code is then 2, not 0. The same goes for the data folders
; when they were to be deleted.
; In an update, or when the uninstaller runs from $INSTDIR itself (the installer's "uninstall first" step, which
; removes uninstall.exe and the folder afterwards), nothing is scheduled for the restart (it would delete the new
; version's files) and no message is shown: the exit code 2 makes the installer stop with its own error instead.
!macro NSIS_HOOK_POSTUNINSTALL
  !insertmacro VOUCH_SAVE_REGISTERS
  Push $R2
  Push $R3
  ${If} $UpdateMode = 1
  ${OrIf} $EXEDIR == $INSTDIR
    ${If} ${FileExists} "$INSTDIR\${MAINBINARYNAME}.exe"
    ${OrIf} ${FileExists} "$INSTDIR\pool-core.exe"
    ${OrIf} ${FileExists} "$INSTDIR\pool-runner.exe"
      SetErrorLevel 2
    ${EndIf}
  ${Else}
    !insertmacro VOUCH_SET_LANG
    StrCpy $R2 0
    StrCpy $R3 ""
    ; the login item: Tauri deletes the Run value; Windows keeps its on/off state (Task Manager > Startup apps) apart
    DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "${PRODUCTNAME}"
    DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run" "${PRODUCTNAME}"
    ${If} ${FileExists} "$INSTDIR\*.*"
      ClearErrors
      Delete /REBOOTOK "$INSTDIR\${MAINBINARYNAME}.exe"
      Delete /REBOOTOK "$INSTDIR\pool-core.exe"
      Delete /REBOOTOK "$INSTDIR\pool-runner.exe"
      ${If} ${FileExists} "$INSTDIR\backends\*.*"
        RMDir /r /REBOOTOK "$INSTDIR\backends"
      ${EndIf}
      RMDir /REBOOTOK "$INSTDIR"
      ${If} ${Errors}
        StrCpy $R2 1
      ${EndIf}
      ${If} ${FileExists} "$INSTDIR\*.*"
        StrCpy $R3 "$INSTDIR"
      ${EndIf}
    ${EndIf}
    ${If} $DeleteAppDataCheckboxState = 1
      SetShellVarContext current
      !insertmacro VOUCH_REMOVE_LEFTOVER "$LOCALAPPDATA\${BUNDLEID}"
      !insertmacro VOUCH_REMOVE_LEFTOVER "$APPDATA\${BUNDLEID}"
    ${EndIf}
    ${If} $R3 != ""
      ${If} $R2 = 1
        !insertmacro VOUCH_TEXT_leftoverDeleteByHand $R6
      ${Else}
        !insertmacro VOUCH_TEXT_leftoverAfterRestart $R6
      ${EndIf}
      DetailPrint "$R6"
      !insertmacro VOUCH_MESSAGE 0x30 1 ; MB_OK | MB_ICONEXCLAMATION
      SetErrorLevel 2
    ${EndIf}
  ${EndIf}
  Pop $R3
  Pop $R2
  !insertmacro VOUCH_RESTORE_REGISTERS
!macroend

; ---- BEGIN installer strings (generated by pool-app/scripts/installer-strings.mjs; edit src-tauri/locales instead)
; "installer.stillRunning"
!macro VOUCH_TEXT_stillRunning out
  StrCpy ${out} "The Vouch Compute agent is still running and could not be stopped, so the installation cannot continue. Try again, or restart the computer and run the installer again."
  ${If} $VouchLang = 1 ; ar
    StrCpy ${out} "لا يزال وكيل Vouch Compute قيد التشغيل وتعذّر إيقافه، لذا لا يمكن متابعة التثبيت. أعد المحاولة، أو أعد تشغيل الكمبيوتر ثم شغّل برنامج التثبيت مرة أخرى."
  ${ElseIf} $VouchLang = 7 ; de
    StrCpy ${out} "Der Agent von Vouch Compute läuft noch und konnte nicht beendet werden, daher kann die Installation nicht fortgesetzt werden. Versuchen Sie es erneut, oder starten Sie den Computer neu und führen Sie das Installationsprogramm noch einmal aus."
  ${ElseIf} $VouchLang = 10 ; es
    StrCpy ${out} "El agente de Vouch Compute sigue en ejecución y no se pudo detener, así que la instalación no puede continuar. Vuelve a intentarlo, o reinicia el equipo y ejecuta de nuevo el instalador."
  ${ElseIf} $VouchLang = 12 ; fr
    StrCpy ${out} "L’agent Vouch Compute est toujours en cours d’exécution et n’a pas pu être arrêté : l’installation ne peut donc pas continuer. Réessayez, ou redémarrez l’ordinateur et relancez le programme d’installation."
  ${ElseIf} $VouchLang = 57 ; hi
    StrCpy ${out} "Vouch Compute एजेंट अभी भी चल रहा है और उसे रोका नहीं जा सका, इसलिए इंस्टॉलेशन जारी नहीं रखा जा सकता। फिर से कोशिश करें, या कंप्यूटर को रीस्टार्ट करके इंस्टॉलर फिर से चलाएँ।"
  ${ElseIf} $VouchLang = 33 ; id
    StrCpy ${out} "Agen Vouch Compute masih berjalan dan tidak dapat dihentikan, sehingga instalasi tidak dapat dilanjutkan. Coba lagi, atau mulai ulang komputer lalu jalankan penginstal sekali lagi."
  ${ElseIf} $VouchLang = 17 ; ja
    StrCpy ${out} "Vouch Compute エージェントがまだ実行中で、停止できませんでした。そのため、インストールを続行できません。もう一度お試しいただくか、コンピューターを再起動してからインストーラーをもう一度実行してください。"
  ${ElseIf} $VouchLang = 18 ; ko
    StrCpy ${out} "Vouch Compute 에이전트가 아직 실행 중이며 중지할 수 없어 설치를 계속할 수 없습니다. 다시 시도하거나, 컴퓨터를 다시 시작한 후 설치 프로그램을 다시 실행하세요."
  ${ElseIf} $VouchLang = 22 ; pt-BR
    StrCpy ${out} "O agente do Vouch Compute ainda está em execução e não pôde ser interrompido, então a instalação não pode continuar. Tente novamente ou reinicie o computador e execute o instalador outra vez."
  ${ElseIf} $VouchLang = 31 ; tr
    StrCpy ${out} "Vouch Compute aracısı hâlâ çalışıyor ve durdurulamadı, bu yüzden kurulum devam edemiyor. Tekrar deneyin ya da bilgisayarı yeniden başlatıp yükleyiciyi yeniden çalıştırın."
  ${ElseIf} $VouchLang = 4 ; zh-CN
    StrCpy ${out} "Vouch Compute 代理程序仍在运行且无法停止，因此安装无法继续。请重试，或重新启动计算机后再次运行安装程序。"
  ${EndIf}
!macroend
; "installer.leftoverAfterRestart"
!macro VOUCH_TEXT_leftoverAfterRestart out
  StrCpy ${out} "Vouch Compute was removed, but some of its files were still in use. They will be deleted when you restart the computer:$\r$\n$\r$\n$R3"
  ${If} $VouchLang = 1 ; ar
    StrCpy ${out} "تمت إزالة Vouch Compute، لكن بعض ملفاته كانت لا تزال قيد الاستخدام. سيتم حذفها عند إعادة تشغيل الكمبيوتر:$\r$\n$\r$\n‪$R3‬"
  ${ElseIf} $VouchLang = 7 ; de
    StrCpy ${out} "Vouch Compute wurde deinstalliert, aber einige seiner Dateien waren noch in Gebrauch. Sie werden beim nächsten Neustart des Computers gelöscht:$\r$\n$\r$\n$R3"
  ${ElseIf} $VouchLang = 10 ; es
    StrCpy ${out} "Se desinstaló Vouch Compute, pero algunos de sus archivos todavía estaban en uso. Se eliminarán cuando reinicies el equipo:$\r$\n$\r$\n$R3"
  ${ElseIf} $VouchLang = 12 ; fr
    StrCpy ${out} "Vouch Compute a été désinstallé, mais certains de ses fichiers étaient encore utilisés. Ils seront supprimés au redémarrage de l’ordinateur :$\r$\n$\r$\n$R3"
  ${ElseIf} $VouchLang = 57 ; hi
    StrCpy ${out} "Vouch Compute हटा दिया गया, लेकिन उसकी कुछ फ़ाइलें अभी भी उपयोग में थीं। कंप्यूटर रीस्टार्ट करने पर ये फ़ाइलें हटा दी जाएँगी:$\r$\n$\r$\n$R3"
  ${ElseIf} $VouchLang = 33 ; id
    StrCpy ${out} "Instalan Vouch Compute telah dihapus, tetapi beberapa filenya masih digunakan. File tersebut akan dihapus saat Anda memulai ulang komputer:$\r$\n$\r$\n$R3"
  ${ElseIf} $VouchLang = 17 ; ja
    StrCpy ${out} "Vouch Compute はアンインストールされましたが、一部のファイルがまだ使用中でした。これらのファイルはコンピューターの再起動時に削除されます：$\r$\n$\r$\n$R3"
  ${ElseIf} $VouchLang = 18 ; ko
    StrCpy ${out} "Vouch Compute가 제거되었지만 일부 파일이 아직 사용 중이었습니다. 이 파일은 컴퓨터를 다시 시작할 때 삭제됩니다:$\r$\n$\r$\n$R3"
  ${ElseIf} $VouchLang = 22 ; pt-BR
    StrCpy ${out} "O Vouch Compute foi desinstalado, mas alguns dos seus arquivos ainda estavam em uso. Eles serão excluídos quando você reiniciar o computador:$\r$\n$\r$\n$R3"
  ${ElseIf} $VouchLang = 31 ; tr
    StrCpy ${out} "Vouch Compute kaldırıldı, ancak bazı dosyaları hâlâ kullanımdaydı. Bu dosyalar bilgisayarı yeniden başlattığınızda silinecek:$\r$\n$\r$\n$R3"
  ${ElseIf} $VouchLang = 4 ; zh-CN
    StrCpy ${out} "Vouch Compute 已卸载，但其部分文件仍在使用中。这些文件将在您重新启动计算机时删除：$\r$\n$\r$\n$R3"
  ${EndIf}
!macroend
; "installer.leftoverDeleteByHand"
!macro VOUCH_TEXT_leftoverDeleteByHand out
  StrCpy ${out} "Vouch Compute was removed, but some of its files could not be deleted. Restart the computer, then delete this folder:$\r$\n$\r$\n$R3"
  ${If} $VouchLang = 1 ; ar
    StrCpy ${out} "تمت إزالة Vouch Compute، لكن تعذّر حذف بعض ملفاته. أعد تشغيل الكمبيوتر، ثم احذف هذا المجلد:$\r$\n$\r$\n‪$R3‬"
  ${ElseIf} $VouchLang = 7 ; de
    StrCpy ${out} "Vouch Compute wurde deinstalliert, aber einige seiner Dateien konnten nicht gelöscht werden. Starten Sie den Computer neu und löschen Sie dann diesen Ordner:$\r$\n$\r$\n$R3"
  ${ElseIf} $VouchLang = 10 ; es
    StrCpy ${out} "Se desinstaló Vouch Compute, pero algunos de sus archivos no se pudieron eliminar. Reinicia el equipo y, después, elimina esta carpeta:$\r$\n$\r$\n$R3"
  ${ElseIf} $VouchLang = 12 ; fr
    StrCpy ${out} "Vouch Compute a été désinstallé, mais certains de ses fichiers n’ont pas pu être supprimés. Redémarrez l’ordinateur, puis supprimez ce dossier :$\r$\n$\r$\n$R3"
  ${ElseIf} $VouchLang = 57 ; hi
    StrCpy ${out} "Vouch Compute हटा दिया गया, लेकिन उसकी कुछ फ़ाइलें हटाई नहीं जा सकीं। कंप्यूटर रीस्टार्ट करें, फिर यह फ़ोल्डर हटाएँ:$\r$\n$\r$\n$R3"
  ${ElseIf} $VouchLang = 33 ; id
    StrCpy ${out} "Instalan Vouch Compute telah dihapus, tetapi beberapa filenya tidak dapat dihapus. Mulai ulang komputer, lalu hapus folder ini:$\r$\n$\r$\n$R3"
  ${ElseIf} $VouchLang = 17 ; ja
    StrCpy ${out} "Vouch Compute はアンインストールされましたが、一部のファイルを削除できませんでした。コンピューターを再起動してから、次のフォルダーを削除してください：$\r$\n$\r$\n$R3"
  ${ElseIf} $VouchLang = 18 ; ko
    StrCpy ${out} "Vouch Compute가 제거되었지만 일부 파일을 삭제할 수 없었습니다. 컴퓨터를 다시 시작한 다음 이 폴더를 삭제하세요:$\r$\n$\r$\n$R3"
  ${ElseIf} $VouchLang = 22 ; pt-BR
    StrCpy ${out} "O Vouch Compute foi desinstalado, mas alguns dos seus arquivos não puderam ser excluídos. Reinicie o computador e depois exclua esta pasta:$\r$\n$\r$\n$R3"
  ${ElseIf} $VouchLang = 31 ; tr
    StrCpy ${out} "Vouch Compute kaldırıldı, ancak bazı dosyaları silinemedi. Bilgisayarı yeniden başlatın, ardından bu klasörü silin:$\r$\n$\r$\n$R3"
  ${ElseIf} $VouchLang = 4 ; zh-CN
    StrCpy ${out} "Vouch Compute 已卸载，但其部分文件无法删除。请重新启动计算机，然后删除此文件夹：$\r$\n$\r$\n$R3"
  ${EndIf}
!macroend
; "installer.keepData"
!macro VOUCH_TEXT_keepData out
  StrCpy ${out} "Keep downloaded AI models and settings for a reinstall"
  ${If} $VouchLang = 1 ; ar
    StrCpy ${out} "الاحتفاظ بنماذج الذكاء الاصطناعي والإعدادات لإعادة التثبيت"
  ${ElseIf} $VouchLang = 7 ; de
    StrCpy ${out} "KI-Modelle und Einstellungen für Neuinstallation behalten"
  ${ElseIf} $VouchLang = 10 ; es
    StrCpy ${out} "Conservar los modelos de IA y los ajustes para reinstalar"
  ${ElseIf} $VouchLang = 12 ; fr
    StrCpy ${out} "Garder les modèles d’IA et les réglages pour réinstaller"
  ${ElseIf} $VouchLang = 57 ; hi
    StrCpy ${out} "दोबारा इंस्टॉल के लिए AI मॉडल और सेटिंग्स रखें"
  ${ElseIf} $VouchLang = 33 ; id
    StrCpy ${out} "Simpan model AI dan pengaturan untuk instalasi ulang"
  ${ElseIf} $VouchLang = 17 ; ja
    StrCpy ${out} "再インストール用に AI モデルと設定を残す"
  ${ElseIf} $VouchLang = 18 ; ko
    StrCpy ${out} "다시 설치할 수 있도록 AI 모델과 설정 유지"
  ${ElseIf} $VouchLang = 22 ; pt-BR
    StrCpy ${out} "Manter os modelos de IA e as configurações para reinstalar"
  ${ElseIf} $VouchLang = 31 ; tr
    StrCpy ${out} "Modelleri ve ayarları yeniden kurulum için sakla"
  ${ElseIf} $VouchLang = 4 ; zh-CN
    StrCpy ${out} "保留已下载的 AI 模型和设置，以便重新安装"
  ${EndIf}
!macroend
; "installer.deleteData"
!macro VOUCH_TEXT_deleteData out
  StrCpy ${out} "Also delete the app data and the device key"
  ${If} $VouchLang = 1 ; ar
    StrCpy ${out} "حذف بيانات التطبيق ومفتاح الجهاز أيضًا"
  ${ElseIf} $VouchLang = 7 ; de
    StrCpy ${out} "Auch App-Daten und Geräteschlüssel löschen"
  ${ElseIf} $VouchLang = 10 ; es
    StrCpy ${out} "Borrar también los datos y la clave del dispositivo"
  ${ElseIf} $VouchLang = 12 ; fr
    StrCpy ${out} "Supprimer aussi les données et la clé de l’appareil"
  ${ElseIf} $VouchLang = 57 ; hi
    StrCpy ${out} "ऐप डेटा और डिवाइस कुंजी भी हटाएँ"
  ${ElseIf} $VouchLang = 33 ; id
    StrCpy ${out} "Hapus juga data aplikasi dan kunci perangkat"
  ${ElseIf} $VouchLang = 17 ; ja
    StrCpy ${out} "アプリのデータとデバイスの鍵も削除する"
  ${ElseIf} $VouchLang = 18 ; ko
    StrCpy ${out} "앱 데이터와 기기 키도 삭제"
  ${ElseIf} $VouchLang = 22 ; pt-BR
    StrCpy ${out} "Apagar também os dados do app e a chave do dispositivo"
  ${ElseIf} $VouchLang = 31 ; tr
    StrCpy ${out} "Uygulama verilerini ve cihaz anahtarını da sil"
  ${ElseIf} $VouchLang = 4 ; zh-CN
    StrCpy ${out} "同时删除应用数据和设备密钥"
  ${EndIf}
!macroend
; ---- END installer strings

; The uninstall page's data checkbox label (see the top of this file), in the Windows display language. The uninstall
; step of a reinstall runs from $INSTDIR; a real uninstall runs from a temporary copy.
Function un.VouchGuiInit
  !insertmacro VOUCH_SET_LANG
  ${If} $EXEDIR == $INSTDIR
    !insertmacro VOUCH_TEXT_deleteData $VouchDataLabel
  ${Else}
    !insertmacro VOUCH_TEXT_keepData $VouchDataLabel
  ${EndIf}
FunctionEnd
