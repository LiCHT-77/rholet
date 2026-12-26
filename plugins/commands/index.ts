import { definePlugin } from "@rholet/sdk";

export default definePlugin((rholet) => {
  rholet.commands.register({
    name: "help",
    description: "List the available commands",
    run: () =>
      rholet.commands
        .list()
        .map((command) => `/${command.name}  ${command.description}`)
        .join("\n"),
  });
  rholet.commands.register({
    name: "model",
    description: "Show or set the model: /model provider/name",
    run(args) {
      const model = args.trim();
      if (!model) return rholet.session.model ?? "no model is set";
      rholet.updateSession({ model });
      return `model set to ${model}`;
    },
  });
  rholet.commands.register({
    name: "effort",
    description: "Show or set the model effort: /effort none|minimal|low|medium|high|xhigh|max|default",
    run(args) {
      const effort = args.trim();
      if (!effort) {
        const current = rholet.session.effort;
        return current && current !== "default" ? current : "the provider default is used";
      }
      rholet.updateSession({ effort });
      return `effort set to ${effort}`;
    },
  });
  rholet.commands.register({
    name: "models",
    description: "List the models of every configured provider",
    run: async () => (await rholet.model.list()).join("\n") || "no provider returned any models",
  });
  rholet.commands.register({
    name: "title",
    description: "Set the session title: /title text",
    run(args) {
      const title = args.trim();
      if (!title) return rholet.session.title ?? "no title is set";
      rholet.updateSession({ title });
      return `title set to ${title}`;
    },
  });
});
