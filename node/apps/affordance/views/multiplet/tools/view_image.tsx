// view_image: the VM reads, checks and shrinks the image (view_image.sh); the model sees it as
// a content part on its next turn only. The node's executor validates the result again
// (result_kind view_image_v1).
import { Tool } from "../../lib/tool.tsx";
import { script } from "./view_image_script.tsx";
import { shellPath } from "./guest.tsx";

const B64 = /^(?:[A-Za-z0-9+/]{4})*(?:[A-Za-z0-9+/]{2}==|[A-Za-z0-9+/]{3}=)?$/;
const MAGIC = {png: "iVBORw0KGgo", jpeg: "/9j/", webp: "UklGR"};

export function viewImage(machine) {
  return async ({ path }) => {
    const r = await machine.call({cmd: `f=${shellPath(path)}\n${script}`, timeout_s: 60, result_kind: "view_image_v1"});
    const out = r.output || "";
    const at = out.indexOf("@@view_image ");
    const nl = at < 0 ? -1 : out.indexOf("\n", at);
    const head = at < 0 ? "" : out.slice(at + 13, nl < 0 ? out.length : nl);
    if (head.startsWith("ERR ")) return `error: ${head.slice(4)}`;
    const b64 = nl < 0 ? "" : out.slice(nl + 1).trim();
    const w = head.trim().split(" ");
    if (!/^OK (png|jpeg|webp) ([0-9]+|\?) ([0-9]+|\?) [0-9]+( .*)?$/.test(head.trim()) ||
        !b64 || b64.length != parseInt(w[4]) || b64.length > 6990508 || !B64.test(b64) || !b64.startsWith(MAGIC[w[1]]) ||
        r.exit != 0 || r.timed_out || r.truncated ||
        !r.image_validation || r.image_validation.version != 1 || r.image_validation.status != "ok") {
      return `error: view_image could not read ${path} (exit ${r.exit}${r.timed_out ? ", timed out" : ""}): ${out.slice(-400)}`;
    }
    const note = w.slice(5).join(" ");
    const size = w[2] == "?" ? "unknown size" : `${w[2]}x${w[3]}`;
    return {result: [{type: "text", text: `${path}, ${size} ${w[1].toUpperCase()}${note ? ", " + note : ""}`},
                     {type: "image_url", image_url: {url: `data:image/${w[1]};base64,${b64}`}}],
            image: {path, size}};
  };
}

// What an image result becomes once the turn that viewed it is past.
export function imageStub(r) {
  return `[image: ${r.image.path} ${r.image.size}, viewed earlier; call view_image again to see it]`;
}

export function ViewImage({ machine }) {
  return <Tool label="view_image" name="view_image" description="Look at an image file on your VM (PNG, JPEG or WebP, up to 5 MB; larger than 1024x1024 is downsized). You see the image on your next turn only; after that it is replaced by a short note, so write down what you need from it."
    schema={{type: "object", properties: {path: {type: "string"}}, required: ["path"]}} fn={viewImage(machine)}>{"[view_image]\n"}</Tool>;
}
