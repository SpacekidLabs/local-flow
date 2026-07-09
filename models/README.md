# LocalFlow Models

LocalFlow expects a local faster-whisper/CTranslate2 model at:

```text
models/distil-small.en/
```

Recommended model: `distil-small.en` or another English Whisper-compatible
CTranslate2 model tuned for Apple Silicon.

The app never downloads a model at runtime. Use `scripts/prepare_model.py` to
copy a model you have already downloaded:

```bash
LOCALFLOW_MODEL_SOURCE=/path/to/distil-small.en python3 scripts/prepare_model.py
```
