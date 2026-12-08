/**
 * Post-login return path. `login(returnTo)` stashes where the person started
 * (e.g. /connect) so the OIDC callback lands them back there instead of on the
 * constellation. Only a same-origin absolute PATH is honored; anything that could
 * leave the origin (`//host`, `/\host`, a scheme, control characters) falls back
 * to "/" so this can never become an open redirect.
 */
export const RETURN_KEY = "memrizz.auth.returnTo";

export function safeReturnPath(raw: string | null | undefined): string {
  if (!raw || typeof raw !== "string") return "/";
  if (raw.length > 512) return "/";
  if (!raw.startsWith("/")) return "/";
  if (raw.startsWith("//")) return "/";
  // Backslashes (browsers treat `/\host` as `//host`) and control characters.
  if (/[\u0000-\u001f\u007f\\]/.test(raw)) return "/";
  return raw;
}
