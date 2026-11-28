NekoTerm for Windows (per-user, no administrator rights)

INSTALL
1. Extract the whole zip anywhere (for example your Downloads folder).
2. Open a normal PowerShell (not "Run as administrator") in the extracted folder and run:

     powershell -ExecutionPolicy Bypass -File .\install.ps1

   Windows PowerShell 5.1 blocks unsigned scripts by default; -ExecutionPolicy Bypass applies only
   to this one command. (PowerShell 7 may need the same if the files came from the internet; you can
   also right-click the zip, choose Properties, and tick Unblock before extracting.)

What it does:
  * copies NekoTerm to %LOCALAPPDATA%\Programs\NekoTerm
  * adds "NekoTerm" to your Start Menu (your own Start Menu folder, not the all-users one)
  * adds an entry in Settings > Apps > Installed apps (HKCU only)
  * does not touch your NekoTerm data (%APPDATA%\nekoterm, or the folder in NEKOTERM_DATA_DIR)

Options: -InstallDir <folder>, -NoShortcut, -NoRegistry, -DryRun (show, change nothing).
Run it again with a newer package to upgrade in place: the files are copied to a temporary folder and
checked first, then swapped in, so a failed install leaves the old one as it was. The folder gets
install-manifest.txt (every file written); the installer refuses a folder that holds other files. Close NekoTerm first; the installer stops
if it is running from the install folder.

The installer refuses to run from an elevated PowerShell. An elevated session can belong to a
different user, so files would end up in the wrong profile. Use -AllowElevated only if you mean it.

UNINSTALL
  Settings > Apps > Installed apps > NekoTerm > Uninstall, or:

     powershell -ExecutionPolicy Bypass -File "%LOCALAPPDATA%\Programs\NekoTerm\uninstall.ps1"

  Your data is kept. Add -RemoveUserData to delete it as well (cannot be undone): it removes only
  NekoTerm's own files (nekoterm.db, its -wal/-shm files, nekoterm-export-*.json) from the data
  folder, and only if that folder is an absolute path holding nekoterm.db (never a drive root, your
  profile folder, or a junction). It prints the folder first.
  uninstall.ps1 works only in an installed copy (it needs install-manifest.txt); the extracted zip
  folder is refused. It removes exactly the files listed in the manifest.

NOT SIGNED
  NekoTerm.exe is not code-signed. Windows SmartScreen may say "Windows protected your PC" the
  first time; choose More info > Run anyway only if you got the zip from a source you trust, and
  compare its SHA-256 with the .sha256 file published with it:

     Get-FileHash .\NekoTerm-<version>-windows-<arch>.zip -Algorithm SHA256

CONPTY
  conpty.dll and OpenConsole.exe are Microsoft's Windows Terminal console components
  (Microsoft.Windows.Console.ConPTY, signed by Microsoft Corporation, MIT licence). Keep them next
  to nekoterm.exe; both are built for this package's CPU architecture, and the package ships that
  pair. If they are missing, NekoTerm uses the console built into Windows instead.

LICENCES
  The licenses folder holds the licence texts and notices that go with this package:
    NekoTerm-LICENSE.txt     NekoTerm's own licence (PolyForm Noncommercial License 1.0.0).
    THIRD-PARTY-RUST.txt     the licence texts and notices of every Rust crate compiled into
                             nekoterm.exe and the installer (name, version, declared licence, text),
                             and the notices of the Rust standard library (Part 3).
    ConPTY-MIT-LICENSE.txt   the microsoft/terminal MIT licence (Copyright (c) Microsoft
                             Corporation.), which covers conpty.dll and OpenConsole.exe.
    ConPTY-NOTICE.txt        what the ConPTY package is, its version, and the third-party
                             notices of OpenConsole (NOTICE.md of microsoft/terminal).
  The single-file portable NekoTerm has no folder: run "NekoTerm-portable-<version>-<arch>.exe
  --license" for NekoTerm's licence and "--third-party" for the Rust crate notices (it uses the
  console built into Windows, so it contains no ConPTY components).
  ConPTY-NOTICE.txt includes the third-party notices of OpenConsole (NOTICE.md of microsoft/terminal,
  pinned to a commit; see the top of that file).
