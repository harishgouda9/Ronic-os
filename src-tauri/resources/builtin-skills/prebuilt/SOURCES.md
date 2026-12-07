# Prebuilt skills

These playbooks ship with Ronic OS and install into the workspace on launch.

| Skill | Upstream |
| --- | --- |
| find-skills | https://github.com/vercel-labs/skills/tree/main/skills/find-skills |
| grill-me | https://github.com/mattpocock/skills/tree/main/skills/productivity/grill-me |
| agent-browser | https://github.com/vercel-labs/agent-browser/tree/main/skills/agent-browser |
| improve-codebase-architecture | https://github.com/mattpocock/skills/tree/main/skills/engineering/improve-codebase-architecture |
| computer-use | https://github.com/stablyai/orca/tree/main/skills/computer-use |
| code-review | https://github.com/mattpocock/skills/tree/main/skills/engineering/code-review |
| vercel-react-best-practices | https://github.com/vercel-labs/agent-skills/tree/main/skills/react-best-practices |
| remotion-to-hyperframes | https://github.com/heygen-com/hyperframes/tree/main/skills/remotion-to-hyperframes |
| hyperframes-cli | https://github.com/heygen-com/hyperframes/tree/main/skills/hyperframes-cli |
| composio | https://github.com/ComposioHQ/composio (skill `composio`, installed with `npx skills add ComposioHQ/composio --skill composio -y`) |

Copied 2026-10-17. License texts are in `notices/`. `vercel-react-best-practices` declares MIT in its SKILL.md. That repository has no separate LICENSE file. The Composio skill is the upstream router from ComposioHQ/composio.

## NVIDIA Agent Skills (added 2026-10-28)

| Skill | Upstream |
| --- | --- |
| accelerated-computing-cudf | https://github.com/NVIDIA/skills/tree/main/skills/accelerated-computing-cudf |
| cuopt-numerical-optimization-api | https://github.com/NVIDIA/skills/tree/main/skills/cuopt-numerical-optimization-api |
| cuopt-numerical-optimization-formulation | https://github.com/NVIDIA/skills/tree/main/skills/cuopt-numerical-optimization-formulation |

NVIDIA skills are dual-licensed under Apache-2.0 and CC-BY-4.0. License texts are in `notices/`. Each skill includes a `skill-card.md` governance manifest documenting permissions, dependencies, and risks per the NVIDIA Agent Skills specification.

## OpenDataLab MinerU (added 2026-10-28)

| Skill | Upstream |
| --- | --- |
| mineru | https://github.com/opendatalab/MinerU |

MinerU is licensed under the MinerU Open Source License (Apache-2.0 base). Converts PDFs, DOCX, PPTX, and scanned documents into structured Markdown, LaTeX math, and tables for LLM agents. License notice is in `notices/mineru-LICENSE.txt`.

## Ponytail (added 2026-11-06)

| Skill | Upstream |
| --- | --- |
| ponytail | https://github.com/DietrichGebert/ponytail/tree/main/skills/ponytail |
| ponytail-review | https://github.com/DietrichGebert/ponytail/tree/main/skills/ponytail-review |
| ponytail-audit | https://github.com/DietrichGebert/ponytail/tree/main/skills/ponytail-audit |
| ponytail-debt | https://github.com/DietrichGebert/ponytail/tree/main/skills/ponytail-debt |
| ponytail-gain | https://github.com/DietrichGebert/ponytail/tree/main/skills/ponytail-gain |
| ponytail-help | https://github.com/DietrichGebert/ponytail/tree/main/skills/ponytail-help |

MIT. License text is in `notices/ponytail-LICENSE.txt`.

## Reverse API Engineer (added 2026-11-21)

| Skill | Upstream |
| --- | --- |
| reverse-api-engineer | https://github.com/kalil0321/reverse-api-engineer/tree/main/skills/reverse-api-engineer |

MIT. License text is in `notices/reverse-api-engineer-LICENSE.txt`. The skill is the playbook only. The `reverse-api-engineer` CLI stays a separate install.

## HyperFrames video skills (added 2026-11-22)

| Skill | Upstream |
| --- | --- |
| hyperframes | https://github.com/heygen-com/hyperframes/tree/main/skills/hyperframes |
| hyperframes-core | https://github.com/heygen-com/hyperframes/tree/main/skills/hyperframes-core |
| hyperframes-animation | https://github.com/heygen-com/hyperframes/tree/main/skills/hyperframes-animation |
| hyperframes-audio | https://github.com/heygen-com/hyperframes/tree/main/skills/hyperframes-audio |
| hyperframes-creative | https://github.com/heygen-com/hyperframes/tree/main/skills/hyperframes-creative |
| hyperframes-keyframes | https://github.com/heygen-com/hyperframes/tree/main/skills/hyperframes-keyframes |
| hyperframes-registry | https://github.com/heygen-com/hyperframes/tree/main/skills/hyperframes-registry |
| hyperframes-studio | https://github.com/heygen-com/hyperframes/tree/main/skills/hyperframes-studio |
| media-use | https://github.com/heygen-com/hyperframes/tree/main/skills/media-use |
| style-sampling | https://github.com/heygen-com/hyperframes/tree/main/skills/style-sampling |
| reverse-any-video | https://github.com/heygen-com/hyperframes/tree/main/skills/reverse-any-video |
| slideshow | https://github.com/heygen-com/hyperframes/tree/main/skills/slideshow |
| figma | https://github.com/heygen-com/hyperframes/tree/main/skills/figma |

Apache-2.0. License text is in `notices/hyperframes-LICENSE.txt`. The skills are playbooks plus their reference files and Node helpers. `plugin.json` pins the matching HyperFrames CLI release (0.9.80) so `scripts/plugin-cli.mjs` runs it through `npx`. Rendering requires Node.js 22 or newer, FFmpeg, and a Chromium build that the CLI downloads on first use; `npx hyperframes doctor` checks them. `media-use` signs in to HeyGen only for hosted media and generation, and `figma` needs a read-only `FIGMA_TOKEN` for Figma imports.
