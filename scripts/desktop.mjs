import { execFile, spawn } from "node:child_process";
import { copyFileSync, existsSync, mkdirSync, writeFileSync } from "node:fs";
import { get as httpGet } from "node:http";
import { homedir } from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

export const DEV_PORT = 1420;

/** Keep Rust's build output out of a space-containing Windows checkout. */
export function defaultBuildCacheDir(platform = process.platform, env = process.env, home = homedir()) {
  const join = platform === "win32" ? path.win32.join : path.posix.join;
  if (platform === "win32") {
    return join(env.LOCALAPPDATA || join(home, "AppData", "Local"), "ronicos-target");
  }
  if (platform === "darwin") {
    return join(env.HOME || home, "Library", "Caches", "ronicos-target");
  }
  return join(env.XDG_CACHE_HOME || join(env.HOME || home, ".cache"), "ronicos-target");
}

export function desktopBinaryName(platform = process.platform) {
  return platform === "win32" ? "ronicos.exe" : "ronicos";
}

export function isOurDevServer(html) {
  // The older Desktop checkout uses the same <title> and was being reused.
  return typeof html === "string" && html.includes('name="ronic-app" content="ronicos"');
}

export function isForeignRonicServer(html) {
  if (typeof html !== "string" || isOurDevServer(html)) return false;
  return html.includes("<title>Ronic OS</title>") || html.includes("RonicWorkspace");
}

// The states a dev launch can be in.
//   port-taken       – another program owns 1420; we must not touch it.
//   replace-foreign  – an older Ronic checkout owns 1420; close it and start this one.
//   already-running  – this checkout's dev server AND a desktop window; reuse it.
//   stale-server     – this dev server is up but the window died; safe to relaunch.
//   orphaned-window  – the dev server is gone but an old desktop exe is still
//                      up (it renders a permanent "can't reach this page").
//                      The caller must kill that orphan before relaunching.
export function devLaunchDecision({ portBusy, ours, foreign = false, appRunning }) {
  if (!portBusy) return appRunning === true ? "orphaned-window" : "launch";
  if (!ours && foreign) return "replace-foreign";
  if (!ours) return "port-taken";
  if (appRunning === false) return "stale-server";
  return "already-running";
}

function probeDevServer(timeoutMs = 5000) {
  return new Promise((resolve) => {
    let settled = false;
    let html = "";
    const done = (result) => {
      if (settled) return;
      settled = true;
      resolve(result);
    };
    const req = httpGet({ host: "127.0.0.1", port: DEV_PORT, path: "/" }, (res) => {
      res.setEncoding("utf8");
      res.on("data", (chunk) => {
        html += chunk;
        if (html.length > 16384) req.destroy();
      });
      res.on("end", () => done({ busy: true, html }));
      res.on("close", () => done({ busy: true, html }));
      res.on("error", () => done({ busy: true, html }));
    });
    req.setTimeout(timeoutMs, () => {
      // A slow answer still proves a server owns the port; keep what arrived.
      req.destroy();
      done({ busy: true, html });
    });
    req.on("error", (error) => {
      // No listener refuses the connection. Anything else means it is taken.
      done({ busy: error?.code !== "ECONNREFUSED", html });
    });
  });
}

function desktopAppRunning() {
  if (process.platform !== "win32") {
    return new Promise((resolve) => {
      execFile("pgrep", ["-x", "ronicos"], { windowsHide: true }, (error, stdout) => {
        resolve(error ? null : Boolean(stdout?.trim()));
      });
    });
  }
  return new Promise((resolve) => {
    execFile("tasklist", ["/FI", "IMAGENAME eq ronicos.exe", "/NH"], { windowsHide: true }, (error, stdout) => {
      resolve(error ? null : /ronicos\.exe/i.test(stdout ?? ""));
    });
  });
}

function focusDesktopWindow() {
  if (process.platform === "darwin") {
    return new Promise((resolve) => {
      execFile("osascript", ["-e", 'tell application "Ronic OS" to activate'], { windowsHide: true }, (error) => resolve(!error));
    });
  }
  if (process.platform === "linux") {
    return new Promise((resolve) => {
      execFile("wmctrl", ["-a", "Ronic OS"], { windowsHide: true }, (error) => resolve(!error));
    });
  }
  if (process.platform !== "win32") return Promise.resolve(false);
  return new Promise((resolve) => {
    execFile(
      "powershell.exe",
      ["-NoProfile", "-Command", "$shell = New-Object -ComObject WScript.Shell; [void]$shell.AppActivate('Ronic OS')"],
      { windowsHide: true },
      (error) => resolve(!error),
    );
  });
}

// Force-close every running desktop exe. Used to clear an orphaned window
// (one whose dev server died) so a fresh, healthy instance can take its place.
function killDesktopApp() {
  if (process.platform !== "win32") {
    return new Promise((resolve) => {
      execFile("pkill", ["-x", "ronicos"], { windowsHide: true }, () => resolve(true));
    });
  }
  return new Promise((resolve) => {
    execFile("taskkill", ["/IM", "ronicos.exe", "/F"], { windowsHide: true }, () => {
      execFile(
        "powershell.exe",
        [
          "-NoProfile",
          "-Command",
          "Get-CimInstance Win32_Process -Filter \"Name = 'msedgewebview2.exe'\" | Where-Object { $_.CommandLine -like '*ronicos*' } | ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }",
        ],
        { windowsHide: true },
        () => resolve(true),
      );
    });
  });
}

function killPortProcess(port) {
  if (process.platform !== "win32") {
    return new Promise((resolve) => {
      execFile("lsof", ["-ti", `:${port}`], { windowsHide: true }, (error, stdout) => {
        if (error || !stdout) {
          resolve(false);
          return;
        }
        for (const value of stdout.split(/\s+/)) {
          const pid = Number(value);
          if (Number.isInteger(pid) && pid > 0 && pid !== process.pid) {
            try {
              process.kill(pid, "SIGKILL");
            } catch {
              // The process can exit between lsof and kill.
            }
          }
        }
        resolve(true);
      });
    });
  }
  return new Promise((resolve) => {
    execFile(
      "powershell.exe",
      ["-NoProfile", "-Command", `Get-NetTCPConnection -LocalPort ${port} -ErrorAction SilentlyContinue | ForEach-Object { Stop-Process -Id $_.OwningProcess -Force -ErrorAction SilentlyContinue }`],
      { windowsHide: true },
      () => resolve(true),
    );
  });
}

function rememberDevRoot(root) {
  const home = path.join(process.env.USERPROFILE || process.env.HOME || homedir(), ".ronicos");
  mkdirSync(home, { recursive: true });
  writeFileSync(path.join(home, "dev-root"), root, "utf8");
}

async function main() {
  const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");

  const tauriArgs = process.argv.slice(2);
  if (tauriArgs.length === 0) tauriArgs.push("dev");

  if (tauriArgs[0] === "dev") {
    rememberDevRoot(root);
    const probe = await probeDevServer();
    const appRunning = await desktopAppRunning();
    const decision = devLaunchDecision({
      portBusy: probe.busy,
      ours: isOurDevServer(probe.html),
      foreign: isForeignRonicServer(probe.html),
      appRunning,
    });
    if (decision === "replace-foreign") {
      console.log(`Port ${DEV_PORT} is an older Ronic checkout, so the window is showing that version.`);
      console.log("Closing that window and its dev server so this Ronic OS can start...");
      await killDesktopApp();
      await killPortProcess(DEV_PORT);
      await new Promise((resolve) => setTimeout(resolve, 800));
    }
    if (decision === "already-running") {
      await focusDesktopWindow();
      console.log("Ronic OS is already running. Its window was brought to the front.");
      console.log("Close that window (or stop its terminal) before starting another copy.");
      return;
    }
    if (decision === "orphaned-window") {
      console.log(`An old Ronic OS window is still open but its dev server (port ${DEV_PORT}) is gone.`);
      console.log("Closing that stranded window so a fresh one can start...");
      await killDesktopApp();
      // Give the OS a moment to release the process before we relaunch.
      await new Promise((resolve) => setTimeout(resolve, 800));
    }
    if (decision === "stale-server") {
      console.log(`A leftover dev server was holding port ${DEV_PORT} while the window was closed.`);
      console.log("Cleaning up port so a fresh desktop window can start...");
      await killPortProcess(DEV_PORT);
      await new Promise((resolve) => setTimeout(resolve, 800));
    }
    if (decision === "port-taken") {
      console.error(`Port ${DEV_PORT} is already in use by another program, so the desktop window cannot start.`);
      console.error(`Close that program, or stop the terminal using port ${DEV_PORT}, then run it again.`);
      process.exit(1);
    }
  }

  const home = process.env.USERPROFILE || process.env.HOME || homedir();
  const targetDir = process.env.CARGO_TARGET_DIR || defaultBuildCacheDir();
  const cargoBin = path.join(home, ".cargo", "bin");
  const gnuBin = path.join(home, ".rustup", "toolchains", "stable-x86_64-pc-windows-gnu", "bin");
  const toolPaths = process.platform === "win32" ? [cargoBin, gnuBin] : [cargoBin];
  const env = {
    ...process.env,
    CARGO_TARGET_DIR: targetDir,
    CARGO_TERM_PROGRESS_WHEN: "never",
    PATH: [...toolPaths, process.env.PATH || ""].filter(Boolean).join(path.delimiter),
  };

  console.log("CARGO_TARGET_DIR=" + targetDir);
  const tauri = path.join(root, "node_modules", "@tauri-apps", "cli", "tauri.js");
  const child = spawn(process.execPath, [tauri, ...tauriArgs], {
    cwd: root,
    env,
    stdio: "inherit",
    windowsHide: false,
  });
  child.on("error", (error) => {
    console.error(error);
    process.exit(1);
  });
  child.on("exit", (code) => {
    if (code === 0 && (tauriArgs[0] === "build" || tauriArgs[0] === "dev")) {
      const mode = tauriArgs[0] === "build" ? "release" : "debug";
      const builtBinary = path.join(targetDir, mode, desktopBinaryName());
      const rootExe = path.join(root, "ronicos.exe");
      if (process.platform === "win32" && existsSync(builtBinary)) {
        try {
          copyFileSync(builtBinary, rootExe);
          console.log(`Synchronized ${mode} binary to root ronicos.exe successfully.`);
        } catch (copyErr) {
          // If the exe is currently locked by a running process, ignore
        }
      }
    }
    process.exit(code ?? 1);
  });
}

const invokedDirectly = process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url);
if (invokedDirectly) {
  main().catch((error) => {
    console.error(error);
    process.exit(1);
  });
}
