//! The four ways to ask a model for its next step, and to understand what it answers: Ollama's, Anthropic's,
//! OpenAI's newer one, and OpenAI's older one that everyone else speaks.
//!
//! An answer goes back into the conversation exactly as it came, because some providers check that.

use super::{http, Model, Reach};
use crate::provider::Provider;
use serde_json::{json, Value};

pub enum Msg {
    User(String),
    /// In the provider's own words.
    Model(Value),
    Tools(Vec<Outcome>),
}

pub struct Outcome {
    pub id: String,
    pub name: String,
    pub text: String,
    /// JPEGs in base64.
    pub pictures: Vec<String>,
    pub failed: bool,
}

pub struct Call {
    pub id: String,
    pub name: String,
    pub args: Result<Value, String>,
}

#[derive(Debug, PartialEq)]
pub enum End {
    Normal,
    CutOff,
    Declined,
}

pub struct Turn {
    pub text: String,
    pub calls: Vec<Call>,
    pub raw: Value,
    pub end: End,
    /// Input read for the first time, input from the cache, and output.
    pub tokens: [u64; 3],
    /// The provider summed up everything before this answer.
    pub summed_up: bool,
}

pub struct Request<'a> {
    pub reach: &'a Reach,
    pub model: &'a Model,
    pub prompt: &'a str,
    pub effort: Option<&'a str>,
    pub pictures: bool,
    pub longest: u64,
    pub tools: &'a [Value],
    pub history: &'a [Msg],
}

const SHOWN: &str = "The screenshot that belongs to the result above:";
const GONE: &str = "[Older result left out. Look again if you need it.]";

impl Request<'_> {
    pub fn body(&self) -> String {
        match self.reach.provider {
            Provider::Ollama => self.ollama(),
            Provider::Anthropic => self.anthropic(),
            Provider::OpenAi => self.responses(),
            _ => self.completions(),
        }
        .to_string()
    }

    fn pictures<'b>(&self, o: &'b Outcome) -> &'b [String] {
        if self.pictures { &o.pictures } else { &[] }
    }

    /// Each tool with its name, description and parameters.
    fn tools(&self, form: impl Fn(&Value, &Value, &Value) -> Value) -> Vec<Value> {
        self.tools.iter().map(|t| form(&t["name"], &t["description"], &t["inputSchema"])).collect()
    }

    fn ollama(&self) -> Value {
        let mut messages = vec![json!({"role": "system", "content": self.prompt})];
        for m in self.history {
            match m {
                Msg::User(t) => messages.push(json!({"role": "user", "content": t})),
                Msg::Model(raw) => messages.push(raw.clone()),
                Msg::Tools(all) => {
                    messages.extend(all.iter().map(|o| json!({"role": "tool", "tool_name": o.name, "content": o.text})));
                    // Many models only look at pictures that come from the user.
                    let pictures: Vec<_> = all.iter().flat_map(|o| self.pictures(o)).collect();
                    if !pictures.is_empty() {
                        messages.push(json!({"role": "user", "content": SHOWN, "images": pictures}));
                    }
                }
            }
        }
        let tools = self.tools(|n, d, p| json!({"type": "function", "function": {"name": n, "description": d, "parameters": p}}));
        let mut body = json!({"model": self.model.id, "messages": messages, "tools": tools, "stream": true, "keep_alive": http::KEEP});
        // Without this, Ollama may keep so little that it forgets the instructions.
        if let Some(n) = http::ollama_holds(self.reach, self.model) {
            body["options"] = json!({"num_ctx": n});
        }
        body
    }

    fn anthropic(&self) -> Value {
        let mut messages = vec![];
        for m in self.history {
            messages.push(match m {
                Msg::User(t) => json!({"role": "user", "content": [{"type": "text", "text": t}]}),
                Msg::Model(raw) => json!({"role": "assistant", "content": raw}),
                Msg::Tools(all) => {
                    let results = all.iter().map(|o| {
                        let mut content = vec![];
                        if !o.text.is_empty() {
                            content.push(json!({"type": "text", "text": o.text}));
                        }
                        content.extend(self.pictures(o).iter().map(|p| json!({"type": "image", "source": {"type": "base64", "media_type": "image/jpeg", "data": p}})));
                        json!({"type": "tool_result", "tool_use_id": o.id, "content": content, "is_error": o.failed})
                    });
                    json!({"role": "user", "content": results.collect::<Vec<_>>()})
                }
            });
        }
        let mut body = json!({
            "model": self.model.id, "max_tokens": 16_000, "system": self.prompt, "messages": messages,
            "tools": self.tools(|n, d, p| json!({"name": n, "description": d, "input_schema": p})),
            // Every step reads the conversation again, which costs far less from the cache.
            "cache_control": {"type": "ephemeral"},
        });
        if self.model.adaptive {
            body["thinking"] = json!({"type": "adaptive"});
        }
        if let Some(e) = self.effort.filter(|_| self.model.effort) {
            body["output_config"] = json!({"effort": e});
        }
        if self.model.compacts {
            body["context_management"] = json!({"edits": [{"type": "compact_20260112", "trigger": {"type": "input_tokens", "value": self.longest.max(50_000)}}]});
        }
        body
    }

    fn responses(&self) -> Value {
        let mut input = vec![];
        for m in self.history {
            match m {
                Msg::User(t) => input.push(json!({"role": "user", "content": t})),
                Msg::Model(raw) => input.extend(raw.as_array().cloned().unwrap_or_default()),
                Msg::Tools(all) => input.extend(all.iter().map(|o| {
                    let mut output = vec![json!({"type": "input_text", "text": o.text})];
                    output.extend(self.pictures(o).iter().map(|p| json!({"type": "input_image", "image_url": format!("data:image/jpeg;base64,{p}")})));
                    json!({"type": "function_call_output", "call_id": o.id, "output": output})
                })),
            }
        }
        let tools = self.tools(|n, d, p| json!({"type": "function", "name": n, "description": d, "parameters": p, "strict": false}));
        // Nothing stays with OpenAI for later, so its thoughts come along in sealed form.
        let mut body = json!({"model": self.model.id, "instructions": self.prompt, "input": input, "tools": tools, "store": false});
        if let Some(e) = self.effort {
            body["reasoning"] = json!({"effort": e});
            body["include"] = json!(["reasoning.encrypted_content"]);
        }
        body
    }

    fn completions(&self) -> Value {
        let mut messages = vec![json!({"role": "system", "content": self.prompt})];
        for m in self.history {
            match m {
                Msg::User(t) => messages.push(json!({"role": "user", "content": t})),
                Msg::Model(raw) => messages.push(raw.clone()),
                Msg::Tools(all) => {
                    messages.extend(all.iter().map(|o| json!({"role": "tool", "tool_call_id": o.id, "content": o.text})));
                    // Results can only be text here.
                    let pictures = all.iter().flat_map(|o| self.pictures(o)).map(|p| json!({"type": "image_url", "image_url": {"url": format!("data:image/jpeg;base64,{p}")}}));
                    let mut content = vec![json!({"type": "text", "text": SHOWN})];
                    content.extend(pictures);
                    if content.len() > 1 {
                        messages.push(json!({"role": "user", "content": content}));
                    }
                }
            }
        }
        let tools = self.tools(|n, d, p| json!({"type": "function", "function": {"name": n, "description": d, "parameters": p}}));
        let mut body = json!({"model": self.model.id, "messages": messages, "tools": tools});
        if let Some(e) = self.effort.filter(|_| self.reach.provider == Provider::DeepSeek) {
            // It has no medium: its steps are low, high, which is what it uses unless told, and max.
            body["reasoning_effort"] = json!(match e {
                "medium" => "high",
                "high" => "max",
                e => e,
            });
        }
        body
    }
}

/// Arguments come as an object or as text that holds one.
fn arguments(v: &Value) -> Result<Value, String> {
    match v.as_str() {
        Some("") => Ok(json!({})),
        Some(text) => serde_json::from_str(text).map_err(|e| e.to_string()),
        None if v.is_null() => Ok(json!({})),
        None => Ok(v.clone()),
    }
}

fn text(v: &Value) -> String {
    v.as_str().unwrap_or_default().to_string()
}

fn number(v: &Value) -> u64 {
    v.as_u64().unwrap_or(0)
}

pub fn read(provider: Provider, mut m: Value) -> Result<Turn, String> {
    let turn = |text, calls, raw, end, tokens| Turn { text, calls, raw, end, tokens, summed_up: false };
    match provider {
        Provider::Ollama => {
            let raw = m["message"].take();
            let calls = raw["tool_calls"].as_array().into_iter().flatten().enumerate();
            let calls = calls.map(|(n, c)| Call { id: n.to_string(), name: text(&c["function"]["name"]), args: arguments(&c["function"]["arguments"]) }).collect();
            let end = if m["done_reason"] == "length" { End::CutOff } else { End::Normal };
            let cached = number(&m["prompt_eval_cached_count"]);
            Ok(turn(text(&raw["content"]), calls, raw, end, [number(&m["prompt_eval_count"]).saturating_sub(cached), cached, number(&m["eval_count"])]))
        }
        Provider::Anthropic => {
            let raw = m["content"].take();
            let blocks = |kind: &'static str| raw.as_array().into_iter().flatten().filter(move |b| b["type"] == kind);
            let said = blocks("text").map(|b| text(&b["text"])).collect::<Vec<_>>().join("\n\n");
            let calls = blocks("tool_use").map(|b| Call { id: text(&b["id"]), name: text(&b["name"]), args: Ok(b["input"].clone()) }).collect();
            let summed_up = blocks("compaction").any(|b| !b["content"].is_null());
            let end = match m["stop_reason"].as_str() {
                Some("refusal") => End::Declined,
                Some("max_tokens" | "model_context_window_exceeded") => End::CutOff,
                _ => End::Normal,
            };
            let u = &m["usage"];
            let tokens = [number(&u["input_tokens"]) + number(&u["cache_creation_input_tokens"]), number(&u["cache_read_input_tokens"]), number(&u["output_tokens"])];
            Ok(Turn { summed_up, ..turn(said, calls, raw, end, tokens) })
        }
        Provider::OpenAi => {
            if let Some(e) = m["error"]["message"].as_str() {
                return Err(e.into());
            }
            let raw = m["output"].take();
            let items = |kind: &'static str| raw.as_array().into_iter().flatten().filter(move |i| i["type"] == kind);
            let parts = || items("message").flat_map(|i| i["content"].as_array().into_iter().flatten());
            let said = parts().filter_map(|p| p["text"].as_str().or(p["refusal"].as_str())).collect::<Vec<_>>().join("\n\n");
            let calls = items("function_call").map(|i| Call { id: text(&i["call_id"]), name: text(&i["name"]), args: arguments(&i["arguments"]) }).collect();
            let end = match m["incomplete_details"]["reason"].as_str() {
                Some("content_filter") => End::Declined,
                Some(_) => End::CutOff,
                None => End::Normal,
            };
            let cached = number(&m["usage"]["input_tokens_details"]["cached_tokens"]);
            let tokens = [number(&m["usage"]["input_tokens"]).saturating_sub(cached), cached, number(&m["usage"]["output_tokens"])];
            Ok(turn(said, calls, raw, end, tokens))
        }
        _ => {
            if let Some(e) = m["error"]["message"].as_str() {
                return Err(e.into());
            }
            let choice = m.pointer_mut("/choices/0").map(Value::take).unwrap_or_default();
            let said = &choice["message"];
            if !said.is_object() {
                return Err("The answer had nothing in it. Check that the address is right.".into());
            }
            let mut raw = json!({"role": "assistant", "content": said["content"]});
            // What some of them want to see again. Others turn down anything they do not know.
            for key in ["tool_calls", "reasoning_details", "extra_content"] {
                if !said[key].is_null() && said[key] != json!([]) {
                    raw[key] = said[key].clone();
                }
            }
            // DeepSeek refuses to go on unless it sees all its earlier thoughts.
            if provider == Provider::DeepSeek && !said["reasoning_content"].is_null() {
                raw["reasoning_content"] = said["reasoning_content"].clone();
            }
            let calls = said["tool_calls"].as_array().into_iter().flatten();
            let calls = calls.map(|c| Call { id: text(&c["id"]), name: text(&c["function"]["name"]), args: arguments(&c["function"]["arguments"]) }).collect();
            let end = match choice["finish_reason"].as_str() {
                Some("length") => End::CutOff,
                Some("content_filter") => End::Declined,
                // DeepSeek says these when it is overloaded. Half a tool call is of no use.
                Some("insufficient_system_resource" | "aborted") => return Err(format!("{} broke off its answer. Try again in a moment.", provider.name())),
                _ => End::Normal,
            };
            let cached = number(&m["usage"]["prompt_tokens_details"]["cached_tokens"]);
            let tokens = [number(&m["usage"]["prompt_tokens"]).saturating_sub(cached), cached, number(&m["usage"]["completion_tokens"])];
            Ok(turn(text(&said["content"]), calls, raw, end, tokens))
        }
    }
}

/// Lets go of old pictures once there are too many, and of old results when the conversation is `full`.
/// Several at a time, because each change makes the provider read the conversation afresh.
pub fn forget(history: &mut Vec<Msg>, pictures: usize, full: bool) {
    let mut held: Vec<&mut Vec<String>> = history.iter_mut().filter_map(|m| if let Msg::Tools(all) = m { Some(all) } else { None }).flatten().map(|o| &mut o.pictures).filter(|p| !p.is_empty()).collect();
    if held.len() > pictures {
        let old = held.len() - pictures / 3;
        held.iter_mut().take(old).for_each(|p| p.clear());
    }
    if !full {
        return;
    }
    let recent = history.len().saturating_sub(4);
    let mut shortened = false;
    for m in &mut history[..recent] {
        let Msg::Tools(all) = m else { continue };
        for o in all.iter_mut().filter(|o| o.text.len() > GONE.len()) {
            o.text = GONE.into();
            o.pictures.clear();
            shortened = true;
        }
    }
    if !shortened {
        // Whole exchanges go next. A conversation has to begin with the user.
        let half = history.len() / 2;
        if let Some(at) = (1..history.len()).filter(|i| matches!(history[*i], Msg::User(_))).min_by_key(|i| i.abs_diff(half)) {
            history.drain(..at);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn outcome(id: &str) -> Outcome {
        Outcome { id: id.into(), name: "look".into(), text: "A long list of the things that are on the screen right now".into(), pictures: vec!["QUJD".into()], failed: false }
    }

    fn body(provider: Provider, model: Model, raw: Value) -> Value {
        let reach = Reach { provider, address: provider.usual_address().into(), key: None, context: 32_768 };
        let history = [Msg::User("Hi".into()), Msg::Model(raw), Msg::Tools(vec![outcome("c1")]), Msg::User("And?".into())];
        let tools = [json!({"name": "look", "description": "D", "inputSchema": {"type": "object"}})];
        let r = Request { reach: &reach, model: &model, prompt: "P", effort: Some("low"), pictures: true, longest: 160_000, tools: &tools, history: &history };
        serde_json::from_str(&r.body()).unwrap()
    }

    #[test]
    fn claude_gets_its_own_words_back() {
        let content = json!([{"type": "thinking", "thinking": "", "signature": "S"}, {"type": "text", "text": "Looking."}, {"type": "tool_use", "id": "c1", "name": "look", "input": {"all": true}}]);
        let answer = json!({"content": content, "stop_reason": "tool_use", "usage": {"input_tokens": 2, "cache_creation_input_tokens": 5, "cache_read_input_tokens": 40, "output_tokens": 9}});
        let t = read(Provider::Anthropic, answer).unwrap();
        assert!(t.text == "Looking." && t.calls[0].args == Ok(json!({"all": true})) && t.tokens == [7, 40, 9] && t.end == End::Normal && !t.summed_up);
        let b = body(Provider::Anthropic, Model { adaptive: true, effort: true, compacts: true, ..Model::named("claude-x") }, t.raw);
        assert_eq!(b["messages"][1], json!({"role": "assistant", "content": content}));
        assert_eq!(b["messages"][2]["content"][0]["content"][1]["source"]["data"], "QUJD");
        assert!(b["thinking"]["type"] == "adaptive" && b["output_config"]["effort"] == "low" && b["context_management"]["edits"][0]["trigger"]["value"] == 160_000);
        // Older models would turn these down.
        let b = body(Provider::Anthropic, Model::named("claude-old"), json!([]));
        assert!(b["thinking"].is_null() && b["output_config"].is_null() && b["context_management"].is_null());
        assert_eq!(read(Provider::Anthropic, json!({"content": [], "stop_reason": "refusal"})).unwrap().end, End::Declined);
        assert!(read(Provider::Anthropic, json!({"content": [{"type": "compaction", "content": "So far"}]})).unwrap().summed_up);
    }

    #[test]
    fn openai_gets_every_item_back() {
        let output = json!([{"type": "reasoning", "id": "r", "encrypted_content": "E"}, {"type": "function_call", "call_id": "c1", "name": "look", "arguments": "{\"all\":true}"}]);
        let t = read(Provider::OpenAi, json!({"output": output, "usage": {"input_tokens": 50, "input_tokens_details": {"cached_tokens": 30}, "output_tokens": 4}})).unwrap();
        assert!(t.calls[0].id == "c1" && t.calls[0].args == Ok(json!({"all": true})) && t.tokens == [20, 30, 4]);
        let b = body(Provider::OpenAi, Model::named("gpt-x"), t.raw);
        assert!(b["input"][1] == output[0] && b["input"][2] == output[1] && b["store"] == false);
        assert_eq!(b["input"][3]["output"][1]["image_url"], "data:image/jpeg;base64,QUJD");
        let t = read(Provider::OpenAi, json!({"output": [{"type": "message", "content": [{"type": "output_text", "text": "Done."}]}]})).unwrap();
        assert!(t.text == "Done." && t.calls.is_empty());
    }

    #[test]
    fn everyone_else_gets_pictures_from_the_user() {
        let call = json!({"id": "c1", "type": "function", "function": {"name": "look", "arguments": "{oops"}, "extra_content": {"google": {"thought_signature": "T"}}});
        let answer = json!({"choices": [{"message": {"role": "assistant", "content": null, "refusal": null, "tool_calls": [call]}, "finish_reason": "tool_calls"}]});
        let t = read(Provider::Google, answer).unwrap();
        assert!(t.calls[0].args.is_err());
        assert!(t.raw.get("refusal").is_none() && t.raw["tool_calls"][0] == call);
        let b = body(Provider::Google, Model::named("g"), t.raw);
        assert_eq!(b["messages"][3], json!({"role": "tool", "tool_call_id": "c1", "content": outcome("").text}));
        assert_eq!(b["messages"][4]["content"][1]["image_url"]["url"], "data:image/jpeg;base64,QUJD");
        assert!(read(Provider::Custom, json!({"hello": 1})).is_err());
    }

    #[test]
    fn deepseek_gets_its_thoughts_back() {
        let call = json!({"id": "c1", "type": "function", "function": {"name": "look", "arguments": "{}"}});
        let answer = |end: &str| json!({
            "choices": [{"message": {"role": "assistant", "content": "", "reasoning_content": "Hm.", "tool_calls": [call]}, "finish_reason": end}],
            "usage": {"prompt_tokens": 50, "prompt_tokens_details": {"cached_tokens": 30}, "completion_tokens": 4}
        });
        let t = read(Provider::DeepSeek, answer("tool_calls")).unwrap();
        assert!(t.text.is_empty() && t.calls.len() == 1 && t.tokens == [20, 30, 4]);
        let b = body(Provider::DeepSeek, Model::named("d"), t.raw);
        assert!(b["messages"][2]["reasoning_content"] == "Hm." && b["messages"][2]["tool_calls"][0] == call && b["reasoning_effort"] == "low");
        // Others may turn down what they do not know.
        let t = read(Provider::Custom, answer("tool_calls")).unwrap();
        assert!(t.raw.get("reasoning_content").is_none());
        assert!(body(Provider::Custom, Model::named("c"), t.raw).get("reasoning_effort").is_none());
        assert!(read(Provider::DeepSeek, answer("insufficient_system_resource")).is_err_and(|e| e.contains("broke off")));
    }

    #[test]
    fn old_things_are_forgotten_but_not_the_latest() {
        let mut h = vec![Msg::User("One".into())];
        for n in 0..7 {
            h.extend([Msg::Model(json!({})), Msg::Tools(vec![outcome(&n.to_string())])]);
        }
        let count = |h: &[Msg]| h.iter().filter(|m| matches!(m, Msg::Tools(o) if !o[0].pictures.is_empty())).count();
        forget(&mut h, 7, false);
        assert_eq!(count(&h), 7);
        forget(&mut h, 6, false);
        assert!(count(&h) == 2 && matches!(h.last(), Some(Msg::Tools(o)) if !o[0].pictures.is_empty()));
        forget(&mut h, 6, true);
        assert!(matches!(&h[2], Msg::Tools(o) if o[0].text == GONE) && matches!(h.last(), Some(Msg::Tools(o)) if o[0].text != GONE));
        // With only one request there is nothing whole to drop. With two, the older one goes.
        forget(&mut h, 6, true);
        assert_eq!(h.len(), 15);
        h.extend([Msg::User("Two".into()), Msg::Model(json!({}))]);
        forget(&mut h, 6, true);
        forget(&mut h, 6, true);
        assert!(matches!(&h[0], Msg::User(t) if t == "Two"));
    }
}
