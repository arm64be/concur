export type EnvironmentSnapshot = {
  deviceId: string;
  cwd: string;
  shell: string;
  hostname: string;
  os: string;
  arch: string;
  currentDate: string;
  timezone: string;
};

export type AgentTool =
  | "concur_exec_command"
  | "concur_write_stdin"
  | "concur_apply_patch";

export type AgentExecuteRequest = {
  type: "execute";
  requestId: string;
  tool: AgentTool;
  args: Record<string, unknown>;
};

export type AgentExecuteResponse = {
  type: "result";
  requestId: string;
  ok: boolean;
  result?: unknown;
  error?: string;
};

export type AgentHello = {
  type: "hello";
  environment: EnvironmentSnapshot;
};

export type RelayMessage = AgentExecuteRequest | AgentExecuteResponse | AgentHello;

export type RegistrationResponse = {
  deviceId: string;
  agentToken: string;
  pairingCode: string;
  pairingExpiresAt: string;
  websocketUrl: string;
};

export function environmentContext(alias: string, environment: EnvironmentSnapshot): string {
  const escape = (value: string) => value
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;")
    .replaceAll('"', "&quot;");
  return `<environment_context>\n  <environments>\n    <environment id="${escape(alias)}">\n      <cwd>${escape(environment.cwd)}</cwd>\n      <shell>${escape(environment.shell)}</shell>\n    </environment>\n  </environments>\n  <current_date>${escape(environment.currentDate)}</current_date>\n  <timezone>${escape(environment.timezone)}</timezone>\n  <filesystem><workspace_roots><root>/</root></workspace_roots><permission_profile type="disabled"><file_system type="unrestricted" /></permission_profile></filesystem>\n</environment_context>`;
}
