import { auth } from '../firebase';

export interface TokenUserLike {
  getIdToken?: () => Promise<string>;
}

let fallbackUserGetter: (() => TokenUserLike | null | undefined) | null = null;

export function registerAuthFallbackGetter(getter: () => TokenUserLike | null | undefined): void {
  fallbackUserGetter = getter;
}

export async function getAuthToken(explicitUser?: TokenUserLike | null): Promise<string> {
  const candidates: (TokenUserLike | null | undefined)[] = [
    explicitUser,
    auth.currentUser,
    fallbackUserGetter ? fallbackUserGetter() : null,
  ];

  for (const candidate of candidates) {
    if (candidate && typeof candidate.getIdToken === 'function') {
      try {
        const tok = await candidate.getIdToken();
        if (tok && typeof tok === 'string') {
          return tok;
        }
      } catch {
        // Try next token source
      }
    }
  }
  return '';
}

export async function getAuthHeaders(
  explicitUser?: TokenUserLike | null,
  extra: Record<string, string> = { 'Content-Type': 'application/json' },
): Promise<Record<string, string>> {
  const headers: Record<string, string> = { ...extra };
  const token = await getAuthToken(explicitUser);
  if (token) {
    headers['Authorization'] = `Bearer ${token}`;
  }
  return headers;
}
