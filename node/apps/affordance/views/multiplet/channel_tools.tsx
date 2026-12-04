// A session agent's channel tools: every operation is an ask to the fleet's channel Hub
// (channels.tsx). `allow` lists the operations beyond posting that the fleet permits.
import { Tool } from "../lib/tool.tsx";
import { channelAsk } from "./channels.tsx";

export const CHANNEL_OPS = ["create", "join", "leave", "list"];
const CALLS = {list: "`list_channels`", create: "`create_channel(channel)`", join: "`join_channel(channel)`", leave: "`leave_channel(channel)`"};
const quoted = names => names.map(c => "`" + c + "`").join(", ");

// The intro's line about channels. The node assigns them and the hub starts with that
// membership, so an agent is in them from the start without asking.
export function channelIntro(join, allow) {
  if (join.length) {
    const calls = ["list", "create", "join", "leave"].filter(op => allow.includes(op)).map(op => CALLS[op]);
    const use = calls.length ? calls.join(", ") + " and `send_channel_message(channel, text)`" : "`send_channel_message(channel, text)`";
    return `- You belong to ${quoted(join)}. Use ${use} for fleet-local groups. Channel messages identify their channel and stable sender id.\n`;
  }
  return "- You start in no channels. Use `list_channels`, `create_channel(channel)` and `join_channel(channel)` to find or form groups, and `send_channel_message(channel, text)` to post.\n";
}

export function ChannelTools({ hub, allow }) {
  const ask = op => async fields => JSON.stringify(await channelAsk(hub, op, fields));
  const named = {type: "object", properties: {channel: {type: "string"}}, required: ["channel"]};
  return <>
    {allow.includes("create") ? <Tool label="channel_create" name="create_channel" description="Create a public fleet-local channel and join it (idempotent). Names use 1–128 ASCII letters, digits, spaces, _, - or ."
      schema={named} fn={({ channel }) => ask("create")({channel})}>{"[create_channel]\n"}</Tool> : ""}
    {allow.includes("list") ? <Tool label="channel_list" name="list_channels" description="List the channels you belong to, with member counts. Give a channel name to get its stable member ids."
      schema={{type: "object", properties: {channel: {type: "string"}}}} fn={({ channel }) => ask("list")(channel == null ? {} : {channel})}>{"[list_channels]\n"}</Tool> : ""}
    {allow.includes("join") ? <Tool label="channel_join" name="join_channel" description="Join an existing fleet-local channel; you may belong to multiple channels."
      schema={named} fn={({ channel }) => ask("join")({channel})}>{"[join_channel]\n"}</Tool> : ""}
    {allow.includes("leave") ? <Tool label="channel_leave" name="leave_channel" description="Leave a channel, including full_fleet. You may rejoin later. Already queued messages still arrive."
      schema={named} fn={({ channel }) => ask("leave")({channel})}>{"[leave_channel]\n"}</Tool> : ""}
    <Tool label="channel_send" name="send_channel_message" description="Send text to the other members of a channel you belong to. Membership is captured at send time; the result counts the members it was sent to, not reads. At most 4000 characters."
      schema={{type: "object", properties: {channel: {type: "string"}, text: {type: "string"}}, required: ["channel", "text"]}}
      fn={({ channel, text }) => ask("send")({channel, text})}>{"[send_channel_message]\n"}</Tool>
  </>;
}
