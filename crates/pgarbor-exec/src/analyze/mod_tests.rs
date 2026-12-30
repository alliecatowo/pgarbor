    use super::Sampler;
    use pgarbor_types::Datum;

    fn sample(rows: Vec<Vec<Datum>>, want: usize) -> Vec<Vec<Datum>> {
        let mut sampler = Sampler::new(want, 1);
        for (slot, row) in (1..).zip(rows) {
            sampler.push(slot, row, None);
        }
        sampler.finish().0
    }

    #[test]
    fn sample_keeps_physical_order_and_size() {
        let rows: Vec<Vec<Datum>> = (0..10).map(|i| vec![Datum::Int4(i)]).collect();
        assert_eq!(sample(rows.clone(), 20).len(), 10);
        let picked = sample(rows, 4);
        assert_eq!(picked.len(), 4);
        assert!(picked.windows(2).all(|w| matches!((&w[0][0], &w[1][0]), (Datum::Int4(a), Datum::Int4(b)) if a < b)));
        assert!(sample(vec![vec![Datum::Int4(1)]], 0).is_empty());
        let rows: Vec<_> = (0..60_000).map(|i| vec![Datum::Int4(i % 2)]).collect();
        let picked = sample(rows, 30_000);
        assert!(picked.contains(&vec![Datum::Int4(0)]));
        assert!(picked.contains(&vec![Datum::Int4(1)]));
        let rows: Vec<_> = (0..1_000).map(|i| vec![Datum::Int4(i)]).collect();
        assert_eq!(sample(rows.clone(), 100), sample(rows, 100), "the same rows give the same sample");
    }
