-- This fork removed the bundled llama-helper sidecar and generates notes with a
-- local Ollama server instead. Installs configured for the sidecar keep a
-- provider that no longer exists and a GGUF model name Ollama does not know, so
-- point them at the fork's default model rather than letting generation fail.
UPDATE settings
SET provider = 'ollama',
    model = 'qwen3.5:4b'
WHERE provider IN ('builtin-ai', 'local-llama', 'localllama');
