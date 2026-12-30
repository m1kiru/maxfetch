{
  lib,
  stdenv,
  fetchurl,
  autoPatchelfHook,
  makeWrapper,
  ffmpeg,
  yt-dlp,
}:

let
  release = builtins.fromJSON (builtins.readFile ./release.json);
in
stdenv.mkDerivation {
  pname = "maxfetch";
  inherit (release) version;

  src = fetchurl {
    url = "https://github.com/m1kiru/maxfetch/releases/download/v${release.version}/maxfetch-v${release.version}-x86_64-unknown-linux-gnu.tar.gz";
    inherit (release) hash;
  };

  nativeBuildInputs = [
    autoPatchelfHook
    makeWrapper
  ];
  buildInputs = [ stdenv.cc.cc.lib ];
  dontConfigure = true;
  dontBuild = true;
  dontStrip = true;

  installPhase = ''
    runHook preInstall
    install -Dm755 maxfetch "$out/bin/maxfetch"
    install -Dm644 README.md "$out/share/doc/maxfetch/README.md"
    runHook postInstall
  '';

  postFixup = ''
    wrapProgram "$out/bin/maxfetch" \
      --prefix PATH : "${lib.makeBinPath [ ffmpeg yt-dlp ]}"
  '';

  meta = {
    description = "Multi-source music downloader with quality ranking and a TUI";
    homepage = "https://github.com/m1kiru/maxfetch";
    license = lib.licenses.mit;
    mainProgram = "maxfetch";
    platforms = [ "x86_64-linux" ];
    sourceProvenance = [ lib.sourceTypes.binaryNativeCode ];
  };
}
