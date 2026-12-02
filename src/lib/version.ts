import { version } from "../../package.json";

/**
 * Fallback app version for non-Tauri contexts (plain browser / Playwright /
 * tests). Sourced directly from the root `package.json`, which is also the
 * single source of truth referenced by `src-tauri/tauri.conf.json`.
 */
export const APP_VERSION: string = version;
