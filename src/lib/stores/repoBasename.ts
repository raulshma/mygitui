/** Final path segment (`C:\x\repo` and `repo/` both → `repo`). */
export function repoBasename(path: string): string {
  const parts = path.replace(/[\\/]+$/, "").split(/[\\/]/).filter(Boolean);
  return parts.length > 0 ? parts[parts.length - 1]! : path;
}
