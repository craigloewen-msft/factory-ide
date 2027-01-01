# Models from your own servers

The factory gets its models from GitHub Copilot. It can also use a server of your
own that speaks the OpenAI chat API, such as Ollama. List it in
`~/.factory/models.toml`:

```toml
[[server]]
name = "ollama"
url = "http://127.0.0.1:11434/v1"
```

The server has to be running, with its models already downloaded. The factory
only talks to it: it never starts or stops a server, and never downloads, updates
or removes a model.

There is no need to restart after editing the file; reload the page. The models
are in the model picker as `custom/<server>/<model>`. The line above them says
which servers answered, and why one did not.

| Field | |
|---|---|
| `name` | Required. Lowercase letters, digits and dashes. |
| `url` | Required. Where the API is, with its `/v1`. |
| `models` | The models to offer. Left out, every model the server has is offered. |
| `context` | How many tokens of context the server was started with. Only needed when the server does not report it. |
| `api_key_env` | The environment variable that holds the server's key. The key itself is never written here. |

A model can be a name, or a table that says what it can do:

```toml
[[server]]
name = "my-vllm"
url = "http://localhost:8000/v1"
api_key_env = "MY_VLLM_KEY"
models = [{ name = "acme/big", tools = true, images = false, context = 65536 }]
```

Ollama reports all of this itself. Other servers often do not. A model nobody says
can take tools is only ever asked for prose, so it cannot do the work of an order.

## What to know before using one

- **You choose it.** The factory never picks one of these models by itself, for an
  order, a station or a browser test. With `FACTORY_MODEL=mock`, orders stay on
  the offline model whatever is saved.
- **Give Ollama enough context.** An agent's instructions and tools alone take many
  thousands of tokens, and Ollama's default can be 4,096. It is set where Ollama is
  started, with `OLLAMA_CONTEXT_LENGTH`. Setting `context` in the file does not
  change it, and can only lower what Ollama reports.
- **Work that does not fit is refused**, with the numbers. Ollama would otherwise
  drop the start of the conversation without saying so. Token counts are estimated
  at 3 bytes each.
- **Older versions of Ollama** (0.40.0 is one) do not report their context. They are
  taken to serve 2,048 tokens, the least any version has defaulted to. For one of
  those, set `context` to what it was started with, and no more.
- **No cost is shown** for these models.

## An Ollama to try it with

With `wslc`, once:

```bash
wslc run --detach --name ollama --publish 127.0.0.1:11434:11434 \
    --volume ollama:/root/.ollama --env OLLAMA_CONTEXT_LENGTH=32768 \
    ollama/ollama:0.40.26
wslc exec ollama ollama pull smollm2:135m
wslc exec ollama ollama pull qwen3:0.6b
```

`wslc start ollama` starts it again after a restart of the machine. These two
models are far too small for real work: the first only answers in prose, and the
second can use tools. To check the factory against them:

```bash
cargo test -p factory-app --no-default-features --features ssr \
    --test ollama -- --ignored --nocapture
```
