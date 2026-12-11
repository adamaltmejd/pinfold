// Box context and proxy facts, written into pi's system prompt at every start
// so user or profile instructions do not overwrite them. The proxy enforces
// egress.
export default function operatingContext(pi) {
    pi.on("before_agent_start", (event) => {
        const allow = (process.env.PINFOLD_ALLOW ?? "")
            .split(/[\s,]+/)
            .filter(Boolean);
        event.systemPromptOptions.sections.pinfold = [
            "You are running inside an isolated pinfold box. The box is yours: permissions are bypassed because the box itself is the sandbox, so run commands, builds, and tests freely.",
            `The proxy allows only these hosts: ${allow.length > 0 ? allow.join(", ") : "none"}.`,
            "A 403 carrying `Proxy-Status: pinfold` is pinfold's sandbox refusing the request. It is final: do not retry it or route around it. `curl -v` shows the header and its reason.",
        ].join("\n");
    });
}
