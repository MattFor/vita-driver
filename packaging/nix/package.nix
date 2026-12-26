# Nix derivation of vita and vitad; flake.nix passes this repo as src. On NixOS, add the udev rule with
# services.udev.packages = [ vita-driver ], and start vitad from the desktop session or a user unit.
{
  lib,
  stdenv,
  rustPlatform,
  src,
}:
let
  # buildRustPackage builds for an explicit target; its own releaseDir is local to the install hook.
  releaseDir = "target/${stdenv.hostPlatform.rust.cargoShortTarget}/release";
in
rustPlatform.buildRustPackage {
  pname = "vita-driver";
  version = (lib.importTOML "${src}/Cargo.toml").workspace.package.version;
  inherit src;
  cargoLock.lockFile = "${src}/Cargo.lock";
  cargoBuildFlags = [
    "-p"
    "vita-driver-cli"
    "-p"
    "vitad"
  ];
  # The mount tests need /dev/fuse, which the build sandbox does not have; CI runs them.
  doCheck = false;

  installPhase = ''
    runHook preInstall
    patchShebangs packaging/stage
    packaging/stage / "$out" ${releaseDir}
    runHook postInstall
  '';

  meta = {
    description = "Drive, command line and daemon for a modded PlayStation Vita";
    homepage = "https://github.com/MattFor/vita-driver";
    license = lib.licenses.mit;
    mainProgram = "vita";
    platforms = lib.platforms.linux;
  };
}
