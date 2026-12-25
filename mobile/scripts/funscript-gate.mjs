// Compile-time bundler gate for the optional funscript mobile plugin.
//
// Default / App Store builds leave SUZAKU_INCLUDE_FUNSCRIPT unset (or 0):
// `src/plugins/builtin.ts` resolves to the empty default implementation and any
// import of `src/plugins/funscript/*` or `src/plugins/builtin.funscript.ts`
// fails the bundle, guaranteeing zero funscript/Handy/Intiface code or strings
// in the App Store JS bundle.
//
// Opt-in builds (Android APK or sideloaded iOS IPA) can set
// `SUZAKU_INCLUDE_FUNSCRIPT=1` to swap `src/plugins/builtin.ts` for
// `src/plugins/builtin.funscript.ts` at bundle time.

import { dirname, resolve, sep } from "node:path";

export function isFunscriptEnabled(env = process.env) {
  const raw = (env.SUZAKU_INCLUDE_FUNSCRIPT ?? "").trim().toLowerCase();
  return raw === "1" || raw === "true" || raw === "yes";
}

function matchesModule(candidate, targetTs) {
  return candidate === targetTs || `${candidate}.ts` === targetTs;
}

export default function funscriptGatePlugin(context) {
  const enabled = isFunscriptEnabled();
  const builtinDefault = resolve(context.root, "src/plugins/builtin.ts");
  const builtinEnabled = resolve(context.root, "src/plugins/builtin.funscript.ts");
  const funscriptDir = resolve(context.root, "src/plugins/funscript") + sep;
  const funscriptRoot = resolve(context.root, "src/plugins/funscript");

  return {
    name: "suzaku-funscript-gate",
    resolveId(source, importer) {
      if (!importer || !source.startsWith(".")) return null;
      const resolved = resolve(dirname(importer), source);

      if (enabled && matchesModule(resolved, builtinDefault)) {
        return builtinEnabled;
      }

      if (
        !enabled &&
        (matchesModule(resolved, builtinEnabled) ||
          resolved === funscriptRoot ||
          resolved.startsWith(funscriptDir))
      ) {
        throw new Error(
          `Blocked import of "${source}" from "${importer}": funscript is excluded from default/App Store builds. Set SUZAKU_INCLUDE_FUNSCRIPT=1 to include it.`,
        );
      }

      return null;
    },
  };
}
