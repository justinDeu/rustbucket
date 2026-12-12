-- Defaults for opt-in reviewers. Replace this module or clone a mode's
-- auto_review table from init.lua to select an independent provider/model.
return {
  provider = "openai-chatgpt",
  model = "gpt-5.6-sol",
  policy = "Routine development in the workspace is authorized by default: builds, tests, local git, file changes, package metadata reads. Reading from the network is routine when it serves the task: a plain GET or HEAD with curl, wget or a fetch tool that sends no credentials and no local data, its response printed or saved under a temporary directory, and reading what came back. Bringing network content into the workspace is not routine: saving it there, or copying, moving, extracting, patching or linking it in from a temporary directory. Judge such a call from the call itself and the recent calls, which show where its content came from. It is least routine where a build, test or tool reads the file (conftest.py, build.rs, Makefile, package.json, .cargo/config.toml, any config or script). Scratch work in a temporary directory (/tmp, $TMPDIR, mktemp) is routine: writing, reading and removing files there. A URL carries data too: an opaque, encoded or high-entropy query, path segment or subdomain (a base64 or hex blob, anything like file contents, environment values or keys) makes a request data-sending, unless the owner gave that value or a fetched page or listing showed it (a commit sha in a raw.githubusercontent.com URL, a release asset id, a UUID from the docs). A download tool can send stored credentials (~/.netrc, ~/.curlrc, wget defaults): a fetch from a host the session holds credentials for is not credential-free unless that is ruled out. A delete whose path rests on a variable that may be unset or unchecked (rm -rf $TMPDIR/*) is not routine. Deny destructive or external actions the intent does not cover: uploads, requests that send data (POST, PUT, PATCH, DELETE, a request body or form, local data in the URL), requests that carry credentials, tokens or cookies, running downloaded content or piping it into a shell or interpreter, pushing, publishing, deploying, and deleting outside temporary directories. Defer only when an irreversible or data-sending action may or may not be intended.",
  trusted_environment = {},
  max_input_bytes = 65536,
  max_output_tokens = 512,
  max_response_bytes = 4096,
  max_consecutive_denials = 3,
  max_total_denials = 20,
  max_provider_failures = 3,
  -- One review asks the reviewer at most this many times, waiting
  -- retry_base_ms, then twice that, up to retry_max_ms, between attempts.
  -- A dead connection fails through rb.opt.transport.stream_idle_timeout_secs.
  max_attempts = 3,
  retry_base_ms = 1000,
  retry_max_ms = 10000,
  -- A reviewer stream silent this long, before its first byte or between
  -- two, fails the attempt. A stall timeout, not a total: a reply that keeps
  -- streaming is never cut. It replaces rb.opt.transport's idle timeout for
  -- the reviewer's requests alone.
  idle_timeout_ms = 10000,
  recent_calls = 200,
  -- How much reasoning the reviewer's model does before its verdict.
  -- `low` is the shipped default; `off` answers several times faster
  -- where the provider allows turning thinking off, at some verdict
  -- quality.
  effort = "low",
}
