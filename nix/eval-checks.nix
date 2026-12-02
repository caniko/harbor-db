{pkgs}: {
  mkEvalCheck = {
    name,
    assertions,
    runtimeScript ? "",
    resultMessage ? "${name} eval assertions passed",
    nativeBuildInputs ? [],
  }: let
    failedAssertions = builtins.filter (assertion: !assertion.assertion) assertions;
    failureReport =
      builtins.concatStringsSep "\n"
      (builtins.map (a: "  - ${a.name}: ${a.message}") failedAssertions);
    checkedAssertions =
      if failedAssertions == []
      then
        builtins.map
        (assertion: {
          inherit (assertion) name message;
        })
        assertions
      else
        throw "${name}: ${toString (builtins.length failedAssertions)} eval assertion(s) failed:\n${failureReport}";
  in
    pkgs.runCommand name {
      assertionsJson = builtins.toJSON checkedAssertions;
      inherit nativeBuildInputs resultMessage;
    } ''
      mkdir -p "$out"
      printf '%s\n' "$assertionsJson" > "$out/assertions.json"
      ${runtimeScript}
      printf '%s\n' "$resultMessage" > "$out/result"
    '';
}
