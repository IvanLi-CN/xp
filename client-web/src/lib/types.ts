/** Shapes of the daemon's documents. Only fields the page renders are described; the daemon
 *  owns the rest of the payload and the page ignores it. */

export interface Metrics {
  uptime_seconds?: number;
  connections_active?: number;
  connections_total?: number;
  bytes_to_lan?: number;
  bytes_from_lan?: number;
  packets_from_lan?: number;
  dns_queries?: number;
  dns_dropped?: number;
  direct_flows?: number;
  proxy_flows?: number;
  rejected_flows?: number;
}

export type RoutingMode = "global" | "rule" | "direct";

export interface RoutingDiagnostic {
  source: string;
  line: number;
  reason: string;
}

export interface RoutingSummary {
  mode: RoutingMode;
  revision?: number;
  rules_count?: number;
  subscription_rules_count?: number;
  groups_count?: number;
  diagnostics?: RoutingDiagnostic[];
}

export type GroupType = "select" | "url-test" | "fallback" | "load-balance";

export interface ProxyGroup {
  name: string;
  type: GroupType;
  proxies: string[];
  url?: string;
  interval?: number;
  tolerance?: number;
  default_selected?: string;
  strategy?: string;
  lazy?: boolean;
  hidden?: boolean;
  disable_udp?: boolean;
}

export interface RoutingDetail extends RoutingSummary {
  rules?: string[];
  proxy_groups?: ProxyGroup[];
  group_selections?: Record<string, string>;
  global_proxy?: boolean;
}

export interface RoutingReply extends RoutingSummary {
  ok?: boolean;
  applied?: boolean;
}

export interface CoreStatus {
  ok?: boolean;
  error?: string;
  version?: string;
  state?: string;
  metrics?: Metrics;
}

export interface Endpoint {
  id: string;
  kind: string;
  name: string;
  address: string;
}

export interface Subscription {
  url: string;
  interval_secs: number;
  updated_at?: string;
  next_due_at?: string;
  last_attempt_at?: string;
  last_error?: string;
}

export interface ClientConfig {
  path?: string;
  endpoints?: Endpoint[];
  selected?: string;
  subscription?: Subscription | null;
}

export interface Counters {
  since?: string;
  reset_at?: string;
}

export interface ApiStatus {
  version: string;
  core?: CoreStatus;
  counters?: Counters;
  routing?: RoutingSummary;
  config: ClientConfig;
}

export interface ImportReply {
  ok?: boolean;
  imported: number;
  skipped?: string[];
  selected?: string;
}

export interface SubscriptionReply {
  ok?: boolean;
  imported: number;
  skipped?: string[];
}

export interface UpgradeReport {
  upgraded?: boolean;
  version?: string;
  error?: string;
  stage?: string;
  rolled_back?: boolean;
}

export interface UpgradeReply {
  ok?: boolean;
  report?: UpgradeReport;
}

export interface LoginReply {
  ok?: boolean;
  /** Present when the request never reached the token comparison: the daemon's connection
   *  cap, a malformed body, or a request that timed out. */
  error?: string;
}
