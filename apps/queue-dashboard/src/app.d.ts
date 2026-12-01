declare global {
  namespace App {
    interface Platform {
      env?: {
        CLOUDLEASE_ACCESS_AUD?: string;
        CLOUDLEASE_ACCESS_EMAIL?: string;
        CLOUDLEASE_ACCESS_TEAM_DOMAIN?: string;
        CLOUDLEASE_QUEUE?: { fetch(request: Request): Promise<Response> };
        CLOUDLEASE_QUEUE_BASE_URL?: string;
        CLOUDLEASE_OPERATOR_TOKEN?: string;
        VAST_API_KEY?: string;
      };
    }
  }
}

export {};
