NekoTerm for Linux (per-user, no root required)

INSTALL
1. Verify the archive signature (see below), then extract the archive into a
   user-writable folder, for example:

     mkdir -p ~/.local/opt/nekoterm
     tar -xzf NekoTerm-<version>-linux-<arch>.tar.gz --strip-components=1 -C ~/.local/opt/nekoterm

   Keep `install-manifest.txt` next to the `nekoterm` binary in that folder so
   in-app auto-updates can update the installation cleanly without root.

2. Optionally link `nekoterm` onto your PATH and install the desktop entry:

     mkdir -p ~/.local/bin ~/.local/share/applications
     ln -sf ~/.local/opt/nekoterm/nekoterm ~/.local/bin/nekoterm
     sed "s|^Exec=nekoterm|Exec=$HOME/.local/opt/nekoterm/nekoterm|" \
       ~/.local/opt/nekoterm/assets/nekoterm-url-handler.desktop \
       > ~/.local/share/applications/nekoterm-url-handler.desktop

VERIFY THE DOWNLOAD
Every release asset is published with a matching .minisig signature made with
the NekoTerm release key (key id EA8BA53E8E3CAB99). With minisign installed
(https://jedisct1.github.io/minisign/):

  minisign -Vm NekoTerm-<version>-linux-<arch>.tar.gz -p packaging/minisign.pub

The printed trusted comment must read:
  file:NekoTerm-<version>-linux-<arch>.tar.gz version:<version>

DATA AND UNINSTALL
  * User data lives in ~/.local/share/nekoterm (or $XDG_DATA_HOME/nekoterm,
    or the folder in NEKOTERM_DATA_DIR).
  * To uninstall, remove the extracted install folder (e.g. ~/.local/opt/nekoterm)
    and any symlink or desktop entry you created. Your user data is kept unless
    you remove it yourself.

LICENCES
The licenses folder holds:
  NekoTerm-LICENSE.txt     NekoTerm's own licence (PolyForm Noncommercial
                           License 1.0.0).
  THIRD-PARTY-RUST.txt     The licence texts and notices of every Rust crate
                           compiled into the Linux nekoterm binary and the
                           notices of the Rust standard library.
