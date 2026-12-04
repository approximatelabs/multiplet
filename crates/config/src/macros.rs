/// One row per key: `field: type = default, [min ..= max], unit, scope, reload,
/// [legacy platform.json paths (* factor)], (limit(...),) effect, when;`
/// becomes the field of its section's struct and the key's `KeySpec`.
macro_rules! table {
    ($( $section:ident : $Section:ident { $(
        $field:ident : $ty:ty = $default:expr, [$($lo:literal ..= $hi:literal)?], $unit:literal,
        $scope:ident, $reload:ident, [$($from:literal $(* $factor:literal)?),*],
        $(limit($bounds:literal, $at:literal $(, $usage:literal)?),)?
        $effect:literal, $when:literal;
    )* } )*) => {
        $(
            #[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
            #[serde(deny_unknown_fields)]
            pub struct $Section { $( pub $field: $ty, )* }
            impl Default for $Section {
                fn default() -> Self { Self { $( $field: $default, )* } }
            }
        )*
        #[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        pub struct Config { $( pub $section: $Section, )* }

        pub static KEYS: &[$crate::KeySpec] = &[ $( $( $crate::KeySpec {
            name: concat!(stringify!($section), ".", stringify!($field)),
            ty: stringify!($ty),
            unit: $unit,
            lo: table!(@num $($lo)?),
            hi: table!(@num $($hi)?),
            scope: $crate::Scope::$scope,
            reload: $crate::Reload::$reload,
            legacy: &[$( ($from, table!(@factor $($factor)?)) ),*],
            limit: table!(@limit $($bounds, $at $(, $usage)?)?),
            effect: $effect,
            when: $when,
            default: || serde_json::to_value::<$ty>($default).expect("a default is JSON"),
            parse: |key, raw, config| {
                let typed = serde_json::from_value::<$ty>(raw.clone()).or_else(|error| {
                    // An integer key accepts a whole finite float.
                    let whole = raw.as_f64().filter(|n| raw.is_f64() && n.fract() == 0.0 && n.abs() < 9.0e15);
                    whole.map_or(Err(error), |n| serde_json::from_value((n as i64).into()))
                }).map_err(|e| format!("{}: {e} (a {})", key.name, key.type_name()))?;
                let stored = serde_json::to_value(&typed).map_err(|e| format!("{}: {e} (a {})", key.name, key.type_name()))?;
                if stored.is_null() && !raw.is_null() {
                    return Err(format!("{}: {raw} is not a finite number", key.name));
                }
                key.check_range(stored.as_f64())?;
                if let Some(config) = config {
                    config.$section.$field = typed;
                }
                Ok(stored)
            },
        }, )* )* ];
    };
    (@num) => { None };
    (@num $x:literal) => { Some(stringify!($x)) };
    (@factor) => { 1.0 };
    (@factor $x:literal) => { $x as f64 };
    (@limit) => { None };
    (@limit $b:literal, $a:literal) => { Some($crate::Limit { bounds: $b, at_limit: $a, usage: None }) };
    (@limit $b:literal, $a:literal, $u:literal) => { Some($crate::Limit { bounds: $b, at_limit: $a, usage: Some($u) }) };
}
