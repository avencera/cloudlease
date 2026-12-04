import type { ZodType } from 'zod';
import { dashboardErrorSchema, type DashboardError } from '$lib/domain';

export class ApiFailure extends Error {
  constructor(readonly detail: DashboardError) {
    super(detail.message);
  }
}

export async function apiRequest<T>(
  path: string,
  schema: ZodType<T>,
  init?: RequestInit
): Promise<T> {
  let response: Response;
  try {
    response = await fetch(path, {
      ...init,
      headers: { 'content-type': 'application/json', ...init?.headers }
    });
  } catch {
    throw new ApiFailure({
      error: 'dashboard_unavailable',
      message: 'The dashboard server is not available.',
      retryable: true,
      outcome: init?.method !== undefined && init.method !== 'GET' ? 'unknown' : 'settled'
    });
  }
  const value: unknown = await response.json().catch(() => null);
  if (!response.ok) {
    const parsed = dashboardErrorSchema.safeParse(value);
    throw new ApiFailure(
      parsed.success
        ? parsed.data
        : {
            error: 'invalid_response',
            message: 'The queue service returned an unreadable error.',
            retryable: response.status >= 500,
            outcome:
              response.status >= 500 && init?.method !== undefined && init.method !== 'GET'
                ? 'unknown'
                : 'settled'
          }
    );
  }
  const parsed = schema.safeParse(value);
  if (!parsed.success) {
    throw new ApiFailure({
      error: 'invalid_response',
      message: 'The queue service returned data that does not match this dashboard.',
      retryable: false,
      outcome: 'settled'
    });
  }
  return parsed.data;
}
