# The `ftsync` CLI and the `freetube-homesync` tray app; the server ships as a
# container image.
{
  lib,
  rustPlatform,
  pkg-config,
  makeWrapper,
  copyDesktopItems,
  makeDesktopItem,
  zenity,
  # linked (DT_NEEDED)
  gtk3,
  # dlopen'd by tray-icon, see postFixup
  libayatana-appindicator,
}:
rustPlatform.buildRustPackage {
  pname = "ftsync";
  inherit ((lib.importTOML ../crates/client/Cargo.toml).package) version;

  src = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [
      ../Cargo.toml
      ../Cargo.lock
      ../crates
      ../packaging/freetube-homesync.svg
    ];
  };

  cargoLock.lockFile = ../Cargo.lock;
  cargoBuildFlags = [
    "-p"
    "ftsync-client"
    "-p"
    "ftsync-desktop"
  ];
  cargoTestFlags = [
    "-p"
    "ftsync-client"
    "-p"
    "ftsync-desktop"
  ];

  nativeBuildInputs = [
    pkg-config
    makeWrapper
    copyDesktopItems
  ];

  buildInputs = [
    gtk3
    libayatana-appindicator
  ];

  # tray-icon dlopens the appindicator library, so the linker never records it.
  # zenity backs the dialogs (tinyfiledialogs). Nix owns session start (the Home
  # Manager module), so a copy launched from the menu must not register one.
  postFixup = ''
    patchelf --add-rpath ${lib.makeLibraryPath [ libayatana-appindicator ]} $out/bin/freetube-homesync
    wrapProgram $out/bin/freetube-homesync --prefix PATH : ${zenity}/bin \
      --set FTSYNC_AUTOSTART_MANAGED 1
  '';

  postInstall = ''
    install -Dm644 packaging/freetube-homesync.svg $out/share/icons/hicolor/scalable/apps/freetube-homesync.svg
  '';

  # Same as ../packaging/linux/freetube-homesync.desktop.
  desktopItems = [
    (makeDesktopItem {
      name = "freetube-homesync";
      exec = "freetube-homesync";
      icon = "freetube-homesync";
      desktopName = "FreeTube HomeSync";
      comment = "Syncs FreeTube data through a self-hosted server";
      categories = [
        "Network"
        "Utility"
      ];
      startupNotify = false;
    })
  ];

  meta = {
    description = "FreeTube sync client and tray app for a self-hosted freetube-homesync server";
    homepage = "https://github.com/Vianpyro/freetube-homesync";
    mainProgram = "ftsync";
    platforms = lib.platforms.linux;
  };
}
