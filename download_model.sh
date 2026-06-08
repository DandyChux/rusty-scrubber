#!/bin/bash

mkdir -p klaro-gui/resources/models/ner
cd klaro-gui/resources/models/ner

# Download PII DistilBERT-NER model files from Hugging Face
BASE_URL="https://huggingface.co/ab-ai/pii_model_based_on_distilbert/resolve/main"

curl -L -o model.safetensors "$BASE_URL/model.safetensors"
curl -L -o vocab.txt "$BASE_URL/vocab.txt"
curl -L -o tokenizer.json "$BASE_URL/tokenizer.json"
curl -L -o config.json "$BASE_URL/config.json"

echo "Done! Files downloaded:"
ls -lh
