/** The stable server error envelope: `{ "error": { "code", "message" } }`. */
export class ApiError extends Error {
  readonly code: string;
  readonly status: number;
  /** The envelope's `error.errors` list (a `422 rules_invalid` names every problem); empty otherwise. */
  readonly errors: readonly ApiFieldError[];

  constructor(code: string, message: string, status: number, errors: readonly ApiFieldError[] = []) {
    super(message);
    this.name = 'ApiError';
    this.code = code;
    this.status = status;
    this.errors = errors;
  }
}

/** One entry of `error.errors`: a problem with one field of one item. All text is server-supplied. */
export interface ApiFieldError {
  rule_id?: string;
  field: string;
  code: string;
  message: string;
}

function fieldErrors(raw: unknown): ApiFieldError[] {
  if (!Array.isArray(raw)) return [];
  const out: ApiFieldError[] = [];
  for (const e of raw as unknown[]) {
    const o = e as { rule_id?: unknown; field?: unknown; code?: unknown; message?: unknown } | null;
    if (!o || typeof o.field !== 'string' || typeof o.code !== 'string') continue;
    out.push({
      ...(typeof o.rule_id === 'string' ? { rule_id: o.rule_id } : {}),
      field: o.field,
      code: o.code,
      message: typeof o.message === 'string' ? o.message : '',
    });
  }
  return out;
}

/** HTTP 401: no valid session cookie. Callers re-bootstrap or show the sign-in state. */
export class UnauthorizedError extends ApiError {
  constructor(code: string, message: string) {
    super(code, message, 401);
    this.name = 'UnauthorizedError';
  }
}

/**
 * Build the right error for a non-2xx response from its (already read) text.
 * A body that is not the envelope still yields an ApiError: code `unknown`,
 * the real status, and the status text (or a generic line) as the message.
 */
export function errorFromResponse(status: number, statusText: string, text: string): ApiError {
  let code = 'unknown';
  let message = statusText || `request failed with status ${status}`;
  let errors: ApiFieldError[] = [];
  try {
    const parsed: unknown = JSON.parse(text);
    const env = (parsed as { error?: { code?: unknown; message?: unknown; errors?: unknown } } | null)?.error;
    if (env && typeof env.code === 'string' && typeof env.message === 'string') {
      code = env.code;
      message = env.message;
      errors = fieldErrors(env.errors);
    }
  } catch {
    // Not JSON (proxy/HTML error page): keep the fallback.
  }
  return status === 401 ? new UnauthorizedError(code, message) : new ApiError(code, message, status, errors);
}
