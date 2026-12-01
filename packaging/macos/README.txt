NekoTerm for macOS

INSTALL
1. Open the NekoTerm disk image (.dmg).
2. Drag NekoTerm.app into the Applications folder.
3. Eject the disk image and open NekoTerm from Applications.

VERIFY THE DOWNLOAD
Every release asset is published with a matching .minisig signature made with
the NekoTerm release key (key id EA8BA53E8E3CAB99). With minisign installed
(https://jedisct1.github.io/minisign/):

  minisign -Vm NekoTerm-<version>-macos-<arch>.dmg -p packaging/minisign.pub

The printed trusted comment must read:
  file:NekoTerm-<version>-macos-<arch>.dmg version:<version>

GATEKEEPER (IF NOT NOTARIZED)
If this build was not signed and notarized with an Apple Developer ID
certificate, macOS Gatekeeper may block the first launch with an "unidentified
developer" or "cannot be verified" prompt. Only proceed if you downloaded the
disk image from an official release and verified its .minisig signature above:
  * Open System Settings > Privacy & Security, scroll to Security, and choose
    "Open Anyway" for NekoTerm.

DATA AND UNINSTALL
  * User data lives in ~/Library/Application Support/nekoterm (or the folder
    set in NEKOTERM_DATA_DIR).
  * To uninstall, drag NekoTerm.app from Applications to the Trash. Your data
    in Application Support is kept unless you remove that folder yourself.

LICENCES
The licenses folder in this disk image (and inside
NekoTerm.app/Contents/Resources/licenses) holds:
  NekoTerm-LICENSE.txt     NekoTerm's own licence (PolyForm Noncommercial
                           License 1.0.0).
  THIRD-PARTY-RUST.txt     The licence texts and notices of every Rust crate
                           compiled into the macOS nekoterm binary and the
                           notices of the Rust standard library.
