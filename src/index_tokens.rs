//! Inspect the current index analyzer, independent of the query parser.
use super::*;

struct Input {
    name: String,
    text: String,
}
struct State {
    tokens: Vec<String>,
    next: usize,
}

quack_rs::table_bind_callback!(bind, |info| {
    unsafe {
        let b = BindInfo::new(info);
        let arg = |i| {
            let v = b.get_parameter_value(i);
            let s = v.as_str().ok()?;
            // The C string accessor alone would silently truncate embedded NUL.
            (v.display_string()? == format!("'{}'", s.replace('\'', "''"))).then_some(s)
        };
        let (Some(name), Some(text)) = (arg(0), arg(1)) else {
            b.set_error("tantivy_index_tokens: expected non-NULL strings without NUL");
            return;
        };
        b.add_result_column("ordinal", TypeId::BigInt)
            .add_result_column("token", TypeId::Varchar);
        FfiBindData::<Input>::set(
            info,
            Input {
                name: name.trim().to_owned(),
                text,
            },
        );
    }
});

quack_rs::table_init_callback!(init, |info| {
    unsafe {
        let init = InitInfo::new(info);
        init.set_max_threads(1);
        let Some(input) = FfiBindData::<Input>::get_from_init(info) else {
            init.set_error("tantivy_index_tokens: missing arguments");
            return;
        };
        let db = callback_db(init.get_extra_info());
        let idx = db.registry().get(&input.name).cloned();
        let Some(idx) = idx else {
            init.set_error("tantivy_index_tokens: unknown index");
            return;
        };
        match search::index_tokens(&idx, &input.text) {
            Ok(tokens) => FfiInitData::<State>::set(info, State { tokens, next: 0 }),
            Err(e) => init.set_error(&format!("tantivy_index_tokens: {e}")),
        };
    }
});

quack_rs::table_scan_callback!(scan, |info, output| {
    unsafe {
        let chunk = DataChunk::from_raw(output);
        let Some(state) = FfiInitData::<State>::get_mut(info) else {
            chunk.set_size(0);
            return;
        };
        let n = (state.tokens.len() - state.next).min(duckdb_vector_size() as usize);
        let mut positions = chunk.writer(0);
        let mut tokens = chunk.writer(1);
        for i in 0..n {
            let j = state.next + i;
            positions.write_i64(i, (j + 1) as i64);
            tokens.write_varchar(i, &state.tokens[j]);
        }
        state.next += n;
        chunk.set_size(n);
    }
});
