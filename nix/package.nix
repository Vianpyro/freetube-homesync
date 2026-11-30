# The `ftsync` client only; the server ships as a container image.
{ lib, rustPlatform }:
rustPlatform.buildRustPackage {
  pname = "ftsync";
  inherit ((lib.importTOML ../crates/client/Cargo.toml).package) version;

  src = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [
      ../Cargo.toml
      ../Cargo.lock
      ../crates
    ];
  };

  cargoLock.lockFile = ../Cargo.lock;
  cargoBuildFlags = [
    "-p"
    "ftsync-client"
  ];
  cargoTestFlags = [
    "-p"
    "ftsync-client"
  ];

  meta = {
    description = "FreeTube sync client for a self-hosted freetube-homesync server";
    homepage = "https://github.com/Vianpyro/freetube-homesync";
    mainProgram = "ftsync";
    platforms = lib.platforms.linux;
  };
}
