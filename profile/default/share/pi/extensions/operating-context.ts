// Box context and proxy facts, written into pi's system prompt at every start
// so user or profile instructions do not overwrite them. The proxy enforces
// egress.
import fs from "node:fs";

function readStatus() {
    try {
        return JSON.parse(fs.readFileSync("/etc/pinfold/status.json", "utf8"));
    } catch {
        return null;
    }
}

export default function operatingContext(pi) {
    pi.on("before_agent_start", (event) => {
        const status = readStatus();
        const allow = (process.env.PINFOLD_ALLOW ?? "")
            .split(/[\s,]+/)
            .filter(Boolean);
        const lines = [
            "You are running inside an isolated Linux pinfold box, separate from the user's Mac host. The box is yours and is the sandbox, so run commands, builds, and tests freely.",
        ];
        if (status?.project) {
            const p = status.project;
            lines.push(
                `Project: ${p.name} at ${p.path} (${p.mount === "disk" ? "isolated box disk, not on the Mac host" : "shared with the Mac host"}).`,
            );
        }
        if (Array.isArray(status?.mounts) && status.mounts.length > 0) {
            const mounts = status.mounts
                .map((m) => `${m.path} (${m.kind})`)
                .join(", ");
            lines.push(`Host mounts: ${mounts}.`);
        }
        lines.push(
            `The proxy allows only these hosts: ${allow.length > 0 ? allow.join(", ") : "none"}.`,
        );
        if (process.env.REX_BLOCK) {
            lines.push(
                "Rex is active: the user can click box paths to open them or paste/drag small files.",
            );
        }
        const projectPrefix = status?.project?.name ? `${status.project.name}:<path>` : "<project>:<path>";
        lines.push(
            `Files on box-local disks ($HOME, /tmp, /work/...) are not on the Mac host. For host commands or larger transfers, give the user a \`pinfold cp :<path> .\` (or \`pinfold cp :<path> - | <cmd>\`, or from outside the project \`pinfold cp ${projectPrefix} .\`) command; add \`-f\` to overwrite. Full box status is in /etc/pinfold/status.json.`,
        );
        lines.push(
            "A 403 carrying `Proxy-Status: pinfold` is pinfold's sandbox refusing the request. It is final: do not retry it or route around it. `curl -v` shows the header and its reason.",
        );
        event.systemPromptOptions.sections.pinfold = lines.join("\n");
    });
}
