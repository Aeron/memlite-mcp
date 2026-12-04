use std::{
    env,
    hint::black_box,
    mem::size_of,
    path::PathBuf,
    time::{Duration, Instant},
};

use criterion::{Criterion, SamplingMode, Throughput, criterion_group, criterion_main};
use fastembed::{
    EmbeddingModel, TextEmbedding, TextInitOptions,
    similarity::{cosine_similarity, top_k},
};

#[path = "support/search_corpus.rs"]
mod search_corpus;

use search_corpus::{CorpusItem, LabeledQuery, SUITES, corpus, queries};

const DEFAULT_MODEL: &str = "bge-small-en-v1.5";

struct ModelSpec {
    name: &'static str,
    model: EmbeddingModel,
}

fn all_models() -> Vec<ModelSpec> {
    vec![
        ModelSpec {
            name: "bge-small-en-v1.5",
            model: EmbeddingModel::BGESmallENV15,
        },
        ModelSpec {
            name: "bge-base-en-v1.5",
            model: EmbeddingModel::BGEBaseENV15,
        },
        ModelSpec {
            name: "bge-large-en-v1.5",
            model: EmbeddingModel::BGELargeENV15,
        },
        ModelSpec {
            name: "bge-m3",
            model: EmbeddingModel::BGEM3,
        },
    ]
}

fn model_named(name: &str) -> Option<ModelSpec> {
    all_models().into_iter().find(|model| model.name == name)
}

fn selected_models() -> Vec<ModelSpec> {
    let value = match env::var("EMBEDDING_BENCH_MODELS") {
        Ok(value) => value,
        Err(env::VarError::NotPresent) => return vec![model_named(DEFAULT_MODEL).unwrap()],
        Err(error) => panic!("EMBEDDING_BENCH_MODELS is not valid Unicode: {error}"),
    };

    if value.trim() == "all" {
        return all_models();
    }

    let mut selected = Vec::new();
    for name in value.split(',').map(str::trim) {
        let model = model_named(name).unwrap_or_else(|| {
            panic!(
                "unsupported model '{name}'; expected bge-small-en-v1.5, bge-base-en-v1.5, bge-large-en-v1.5, bge-m3, or all"
            )
        });
        if !selected
            .iter()
            .any(|selected: &ModelSpec| selected.name == model.name)
        {
            selected.push(model);
        }
    }
    assert!(!selected.is_empty(), "EMBEDDING_BENCH_MODELS is empty");
    selected
}

fn cache_dir() -> PathBuf {
    env::var_os("EMBEDDING_BENCH_CACHE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            dirs::cache_dir()
                .unwrap_or_else(|| PathBuf::from("."))
                .join("memlite-mcp")
        })
}

fn verify_embeddings(embeddings: &[Vec<f32>], expected: usize, dimensions: usize) {
    assert_eq!(embeddings.len(), expected, "embedding count differs");
    for embedding in embeddings {
        assert_eq!(embedding.len(), dimensions, "embedding dimensions differ");
    }
}

fn report_quality(
    model_name: &str,
    corpus: &[CorpusItem],
    corpus_embeddings: &[Vec<f32>],
    queries: &[LabeledQuery],
    query_embeddings: &[Vec<f32>],
) {
    // Ranking every corpus item with raw cosine scores
    for suite in SUITES {
        let mut count = 0_usize;
        let mut recall_at_1 = 0.0_f64;
        let mut recall_at_3 = 0.0_f64;
        let mut reciprocal_rank = 0.0_f64;
        let mut margin = 0.0_f64;

        for (query, query_embedding) in queries.iter().zip(query_embeddings) {
            if query.suite != suite {
                continue;
            }

            let relevant = corpus
                .iter()
                .position(|item| item.name == query.relevant)
                .expect("query relevant memory is missing");
            let ranking = top_k(query_embedding, corpus_embeddings, corpus_embeddings.len());
            let rank = ranking
                .iter()
                .position(|(index, _)| *index == relevant)
                .expect("relevant memory is missing from ranking")
                + 1;
            let relevant_score = cosine_similarity(query_embedding, &corpus_embeddings[relevant]);
            let best_negative = corpus_embeddings
                .iter()
                .enumerate()
                .filter(|(index, _)| *index != relevant)
                .map(|(_, embedding)| cosine_similarity(query_embedding, embedding))
                .max_by(f32::total_cmp)
                .expect("quality corpus needs a negative memory");

            count += 1;
            recall_at_1 += f64::from(rank <= 1);
            recall_at_3 += f64::from(rank <= 3);
            reciprocal_rank += 1.0 / rank as f64;
            margin += f64::from(relevant_score - best_negative);
        }

        assert!(count > 0, "quality suite has no queries");
        let count = count as f64;
        println!(
            "embedding_quality model={model_name} suite={suite} recall_at_1={:.3} recall_at_3={:.3} mrr={:.3} mean_relevant_best_negative_cosine_margin={:.4}",
            recall_at_1 / count,
            recall_at_3 / count,
            reciprocal_rank / count,
            margin / count,
        );
    }
}

fn benchmark_steady_state(
    criterion: &mut Criterion,
    model_name: &str,
    model: &mut TextEmbedding,
    single_query: &[&str],
    batch_documents: &[&str],
) {
    {
        let mut group = criterion.benchmark_group(format!("embedding_single_query/{model_name}"));
        group.sample_size(10);
        group.sampling_mode(SamplingMode::Flat);
        group.warm_up_time(Duration::from_secs(2));
        group.measurement_time(Duration::from_secs(10));
        group.throughput(Throughput::Elements(1));
        group.bench_function("raw_query", |bencher| {
            bencher.iter(|| {
                black_box(
                    model
                        .embed(black_box(single_query), None)
                        .expect("single query embedding failed"),
                )
            })
        });
        group.finish();
    }

    {
        let mut group =
            criterion.benchmark_group(format!("embedding_batch_32_documents/{model_name}"));
        group.sample_size(10);
        group.sampling_mode(SamplingMode::Flat);
        group.warm_up_time(Duration::from_secs(2));
        group.measurement_time(Duration::from_secs(10));
        group.throughput(Throughput::Elements(32));
        group.bench_function("raw_memories", |bencher| {
            bencher.iter(|| {
                black_box(
                    model
                        .embed(black_box(batch_documents), None)
                        .expect("batch document embedding failed"),
                )
            })
        });
        group.finish();
    }
}

fn milliseconds(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1_000.0
}

fn bench_embedding_models(criterion: &mut Criterion) {
    let cache_dir = cache_dir();
    let corpus = corpus();
    let queries = queries();
    let corpus_texts: Vec<&str> = corpus.iter().map(|item| item.text.as_str()).collect();
    let query_texts: Vec<&str> = queries.iter().map(|query| query.text).collect();
    let batch_documents: Vec<&str> = (0..32)
        .map(|index| corpus[index % 8].text.as_str())
        .collect();
    let single_query = [queries[0].text];

    // Measuring models sequentially to avoid retaining every ONNX session at once
    for spec in selected_models() {
        let info = TextEmbedding::get_model_info(&spec.model).expect("model metadata missing");
        let dimensions = info.dim;
        let bytes_per_vector = dimensions * size_of::<f32>();
        let mib_per_100k_vectors = bytes_per_vector as f64 * 100_000.0 / (1024.0 * 1024.0);

        let init_started = Instant::now();
        let options = TextInitOptions::new(spec.model)
            .with_cache_dir(cache_dir.clone())
            .with_show_download_progress(false);
        let mut model = TextEmbedding::try_new(options).expect("embedding model init failed");
        let cached_init_duration = init_started.elapsed();

        // Embedding quality inputs first so Criterion measures a warmed runtime
        let corpus_started = Instant::now();
        let corpus_embeddings = model
            .embed(corpus_texts.as_slice(), None)
            .expect("initial corpus embedding failed");
        let corpus_duration = corpus_started.elapsed();

        let query_started = Instant::now();
        let query_embeddings = model
            .embed(query_texts.as_slice(), None)
            .expect("initial query embedding failed");
        let query_duration = query_started.elapsed();

        verify_embeddings(&corpus_embeddings, corpus.len(), dimensions);
        verify_embeddings(&query_embeddings, queries.len(), dimensions);

        println!(
            "embedding_model model={} dimensions={} raw_bytes_per_vector={} raw_mib_per_100k_vectors={:.2}",
            spec.name, dimensions, bytes_per_vector, mib_per_100k_vectors,
        );
        println!(
            "embedding_timing model={} cached_init_duration_ms={:.3} initial_corpus_embedding_ms={:.3} initial_query_embedding_ms={:.3} note=first_uncached_run_may_include_download cache_dir={}",
            spec.name,
            milliseconds(cached_init_duration),
            milliseconds(corpus_duration),
            milliseconds(query_duration),
            cache_dir.display(),
        );
        report_quality(
            spec.name,
            &corpus,
            &corpus_embeddings,
            &queries,
            &query_embeddings,
        );
        benchmark_steady_state(
            criterion,
            spec.name,
            &mut model,
            &single_query,
            &batch_documents,
        );
    }
}

criterion_group!(benches, bench_embedding_models);
criterion_main!(benches);
