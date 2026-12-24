//! Attributes, classes and the header bits native code reads.

use {
    crate::{
        Rboolean, Runtime,
        boundary::{ApiResult, Reachable, direct, enter, error},
        globals::{
            R_ClassSymbol, R_DimNamesSymbol, R_DimSymbol, R_NamesSymbol, R_RowNamesSymbol,
            R_TspSymbol,
        },
        runtime,
        strings::c_bytes,
        vectors::{coerce_vector, generic_length, integers, sexp_elt, xlength},
    },
    heap::object::{NA_INTEGER, Sexp, SexpType, gp},
    interp::subset::{checked_time_series, set_dimnames, set_row_names},
    std::ffi::{c_char, c_int},
};

/// Resolves an attribute name given as a symbol or as a character vector.
unsafe fn attribute_symbol(name: Sexp) -> ApiResult<Sexp> {
    match name.kind() {
        SexpType::Symbol => Ok(name),
        SexpType::String if xlength(name)? >= 1 => {
            let name = sexp_elt(name, 0)?;
            Ok(runtime().heap.install_char(name)?)
        }
        _ => Err(error("invalid type for attribute name")),
    }
}

/// `Rf_getAttrib`. Pairlist names come from the tags, and compact row names expand to
/// `1:n`, as in GNU R.
pub unsafe fn get_attrib(object: Sexp, name: Sexp) -> ApiResult<Sexp> {
    let runtime = runtime();
    if object.kind() == SexpType::Char {
        return Err(error("cannot have attributes on a CHARSXP"));
    }
    let name = attribute_symbol(name)?;
    if name == R_NamesSymbol.get()
        && matches!(
            object.kind(),
            SexpType::Pairlist | SexpType::Language | SexpType::Dots
        )
    {
        return pairlist_names(object);
    }
    // A one-dimensional array keeps its names as its only dimnames, as GNU R's
    // `getAttrib` reports them; `tapply` results are such arrays.
    if name == R_NamesSymbol.get() {
        let dim = raw_attribute(object, R_DimSymbol.get());
        if dim.kind() == SexpType::Integer && dim.length() == 1 {
            let dimnames = raw_attribute(object, R_DimNamesSymbol.get());
            if dimnames.kind() == SexpType::List && dimnames.length() >= 1 {
                return crate::vectors::sexp_elt(dimnames, 0);
            }
        }
    }
    let value = raw_attribute(object, name);
    if name == R_RowNamesSymbol.get()
        && value.kind() == SexpType::Integer
        && !value.is_altrep()
        && value.length() == 2
    {
        let values = value.slice::<i32>();
        if values[0] == NA_INTEGER {
            let count = values[1].unsigned_abs() as isize;
            let expanded = runtime.heap.alloc_vector(SexpType::Integer, count)?;
            for (index, slot) in expanded.slice_mut::<i32>().iter_mut().enumerate() {
                *slot = index as i32 + 1;
            }
            return Ok(expanded);
        }
    }
    Ok(value)
}

/// The stored value of an attribute, or `R_NilValue`.
pub unsafe fn raw_attribute(object: Sexp, name: Sexp) -> Sexp {
    let mut cell = object.attrib();
    while cell.kind() == SexpType::Pairlist {
        if cell.tag() == name {
            return cell.car();
        }
        cell = cell.cdr();
    }
    runtime().nil()
}

unsafe fn pairlist_names(list: Sexp) -> ApiResult<Sexp> {
    let runtime = runtime();
    let mut tags = Vec::new();
    let mut cell = list;
    while matches!(
        cell.kind(),
        SexpType::Pairlist | SexpType::Language | SexpType::Dots
    ) {
        tags.push(cell.tag());
        cell = cell.cdr();
    }
    if tags.iter().all(|tag| *tag == runtime.nil()) {
        return Ok(runtime.nil());
    }
    let names = runtime
        .heap
        .alloc_vector(SexpType::String, tags.len() as isize)?;
    runtime.heap.root(names);
    for (index, tag) in tags.iter().enumerate() {
        if tag.kind() == SexpType::Symbol {
            runtime.heap.set_element(names, index, tag.car());
        }
    }
    Ok(names)
}

/// `Rf_setAttrib`, with the checks and conversions R applies to `names`, `dim`, `dimnames`,
/// `class` and `row.names`. Setting `NULL` removes the attribute.
pub unsafe fn set_attrib(object: Sexp, name: Sexp, value: Sexp) -> ApiResult<Sexp> {
    let runtime = runtime();
    let nil = runtime.nil();
    // R lets callers remove an attribute from `NULL`; data.table's unlock relies on it.
    if object == nil && value == nil {
        return Ok(nil);
    }
    if object == nil {
        return Err(error("attempt to set an attribute on NULL"));
    }
    if object.kind() == SexpType::Char {
        return Err(error("cannot set attribute on a CHARSXP"));
    }
    let name = attribute_symbol(name)?;
    runtime.heap.root(name);
    runtime.heap.root(value);
    if value == nil {
        remove_attribute(object, name);
        if name == R_ClassSymbol.get() {
            object.set_object(false);
        }
        return Ok(value);
    }
    if name == R_NamesSymbol.get() {
        return names_gets(object, value);
    }
    if name == R_DimSymbol.get() {
        return dim_gets(object, value);
    }
    if name == R_DimNamesSymbol.get() {
        return dimnames_gets(object, value);
    }
    if name == R_ClassSymbol.get() {
        return class_gets(object, value);
    }
    if name == R_RowNamesSymbol.get() {
        return row_names_gets(object, value);
    }
    if name == R_TspSymbol.get() {
        let value = checked_time_series(object, value)?;
        install_attribute(object, name, value)?;
        return Ok(value);
    }
    install_attribute(object, name, value)?;
    Ok(value)
}

/// Replaces or appends an attribute without any checks.
pub unsafe fn install_attribute(object: Sexp, name: Sexp, value: Sexp) -> ApiResult<()> {
    crate::vectors::refuse_native(object)?;
    let runtime = runtime();
    runtime.heap.root(object);
    let mut cell = object.attrib();
    let mut last = None;
    while cell.kind() == SexpType::Pairlist {
        if cell.tag() == name {
            runtime.heap.set_car(cell, value);
            return Ok(());
        }
        last = Some(cell);
        cell = cell.cdr();
    }
    let nil = runtime.nil();
    let new_cell = runtime
        .heap
        .alloc_triple(SexpType::Pairlist, value, nil, name)?;
    match last {
        Some(last) => runtime.heap.set_cdr(last, new_cell),
        None => runtime.heap.set_attrib(object, new_cell),
    }
    Ok(())
}

pub unsafe fn remove_attribute(object: Sexp, name: Sexp) {
    let runtime = runtime();
    if name == R_NamesSymbol.get()
        && matches!(
            object.kind(),
            SexpType::Pairlist | SexpType::Language | SexpType::Dots
        )
    {
        let mut cell = object;
        while matches!(
            cell.kind(),
            SexpType::Pairlist | SexpType::Language | SexpType::Dots
        ) {
            runtime.heap.set_tag(cell, runtime.nil());
            cell = cell.cdr();
        }
        return;
    }
    // Dimnames without a dim would be an invalid object, so GNU R's `removeAttrib` drops both.
    if name == R_DimSymbol.get() {
        remove_attribute(object, R_DimNamesSymbol.get());
    }
    let mut previous: Option<Sexp> = None;
    let mut cell = object.attrib();
    while cell.kind() == SexpType::Pairlist {
        if cell.tag() == name {
            match previous {
                Some(previous) => runtime.heap.set_cdr(previous, cell.cdr()),
                None => runtime.heap.set_attrib(object, cell.cdr()),
            }
            return;
        }
        previous = Some(cell);
        cell = cell.cdr();
    }
}

pub unsafe fn names_gets(object: Sexp, value: Sexp) -> ApiResult<Sexp> {
    let runtime = runtime();
    let nil = runtime.nil();
    if value == nil {
        remove_attribute(object, R_NamesSymbol.get());
        return Ok(value);
    }
    let names = if value.kind() == SexpType::String && !value.is_object() {
        value
    } else {
        coerce_vector(value, SexpType::String)?
    };
    runtime.heap.root(names);
    let target_length = generic_length(object)?;
    let names_length = xlength(names)?;
    if names_length > target_length {
        return Err(error(format!(
            "'names' attribute [{names_length}] must be the same length as the vector [{target_length}]"
        )));
    }
    if matches!(
        object.kind(),
        SexpType::Pairlist | SexpType::Language | SexpType::Dots
    ) {
        let mut cell = object;
        let mut index = 0;
        while matches!(
            cell.kind(),
            SexpType::Pairlist | SexpType::Language | SexpType::Dots
        ) {
            let name = if (index as isize) < names_length {
                sexp_elt(names, index)?
            } else {
                nil
            };
            let tag = if name != nil && !name.bytes().is_empty() {
                runtime.heap.install_char(name)?
            } else {
                nil
            };
            runtime.heap.set_tag(cell, tag);
            cell = cell.cdr();
            index += 1;
        }
        return Ok(value);
    }
    let names = if names_length < target_length {
        let padded = runtime.heap.alloc_vector(SexpType::String, target_length)?;
        runtime.heap.root(padded);
        let na = runtime.heap.known().na_string;
        for index in 0..target_length as usize {
            let element = if (index as isize) < names_length {
                sexp_elt(names, index)?
            } else {
                na
            };
            runtime.heap.set_element(padded, index, element);
        }
        padded
    } else {
        names
    };
    install_attribute(object, R_NamesSymbol.get(), names)?;
    Ok(names)
}

pub unsafe fn dim_gets(object: Sexp, value: Sexp) -> ApiResult<Sexp> {
    if !object.kind().is_vector() && !object.is_altrep() {
        return Err(error(
            "invalid first argument, must be vector (list or atomic)",
        ));
    }
    if !matches!(
        value.kind(),
        SexpType::Integer | SexpType::Real | SexpType::Logical
    ) {
        return Err(error("invalid second argument, must be vector or NULL"));
    }
    let length = xlength(object)?;
    // As in GNU R, the coerced vector itself becomes the attribute, names and all (sf's raster
    // reader names its dimensions "x" and "y" this way), and the object keeps its own names.
    let dim = crate::vectors::coerce_vector(value, SexpType::Integer)?;
    runtime().heap.root(dim);
    let dims = integers(dim)?;
    if dims.is_empty() {
        return Err(error("length-0 dimension vector is invalid"));
    }
    if dims.contains(&NA_INTEGER) {
        return Err(error("the dims contain missing values"));
    }
    if dims.iter().any(|&extent| extent < 0) {
        return Err(error("the dims contain negative values"));
    }
    let product = dims.iter().fold(1i64, |product, &extent| {
        product.saturating_mul(extent as i64)
    });
    if product != length as i64 {
        // GNU R prints the extents only when both fit in an `int`.
        if product > i32::MAX as i64 || length as i64 > i32::MAX as i64 {
            return Err(error("dims do not match the length of object"));
        }
        return Err(error(format!(
            "dims [product {product}] do not match the length of object [{length}]"
        )));
    }
    remove_attribute(object, R_DimNamesSymbol.get());
    install_attribute(object, R_DimSymbol.get(), dim)?;
    dim.mark_not_mutable();
    Ok(dim)
}

/// `dimnamesgets` shares the interpreter's `dimnames<-`, so C code gets the same coercions
/// (a zero-length component becomes `NULL`, factors become their labels) and the same errors.
pub unsafe fn dimnames_gets(object: Sexp, value: Sexp) -> ApiResult<Sexp> {
    let runtime = runtime();
    crate::vectors::refuse_native(object)?;
    let list = match value.kind() {
        SexpType::Pairlist => crate::lists::pairlist_to_vector(value)?,
        _ => value,
    };
    runtime.heap.root(list);
    set_dimnames(object, list, runtime.nil())?;
    Ok(raw_attribute(object, R_DimNamesSymbol.get()))
}

pub unsafe fn class_gets(object: Sexp, value: Sexp) -> ApiResult<Sexp> {
    let runtime = runtime();
    if value == runtime.nil() || (value.kind() == SexpType::String && xlength(value)? == 0) {
        remove_attribute(object, R_ClassSymbol.get());
        object.set_object(false);
        return Ok(value);
    }
    if value.kind() != SexpType::String {
        return Err(error("attempt to set invalid 'class' attribute"));
    }
    let mut factor = false;
    for index in 0..xlength(value)? as usize {
        factor |= sexp_elt(value, index)?.bytes() == b"factor";
    }
    if factor && object.kind() != SexpType::Integer {
        return Err(error("adding class \"factor\" to an invalid object"));
    }
    install_attribute(object, R_ClassSymbol.get(), value)?;
    object.set_object(true);
    Ok(value)
}

unsafe fn row_names_gets(object: Sexp, value: Sexp) -> ApiResult<Sexp> {
    crate::vectors::refuse_native(object)?;
    runtime().heap.root(value);
    set_row_names(object, value)?;
    Ok(value)
}

pub unsafe fn inherits(object: Sexp, class: &str) -> ApiResult<bool> {
    inherits_bytes(object, class.as_bytes())
}

unsafe fn inherits_bytes(object: Sexp, class: &[u8]) -> ApiResult<bool> {
    if !object.is_object() {
        return Ok(false);
    }
    let classes = raw_attribute(object, R_ClassSymbol.get());
    if classes.kind() != SexpType::String {
        return Ok(false);
    }
    for index in 0..xlength(classes)? as usize {
        if sexp_elt(classes, index)?.bytes() == class {
            return Ok(true);
        }
    }
    Ok(false)
}

/// `Rf_getAttrib`'s direct path: an attribute stored under a symbol, read in place. The
/// value is reachable from `object`, so it needs no root, exactly as in GNU R. A pairlist's
/// names and compact row names are built, so they take the slow path.
#[inline(always)]
unsafe fn get_attrib_direct(object: Sexp, name: Sexp) -> Option<Reachable> {
    let kind = object.kind();
    if name.kind() != SexpType::Symbol || kind == SexpType::Char {
        return None;
    }
    let nil = runtime().nil();
    if name == R_NamesSymbol.get() {
        if matches!(
            kind,
            SexpType::Pairlist | SexpType::Language | SexpType::Dots
        ) {
            return None;
        }
        let (mut names, mut dim, mut dimnames) = (nil, nil, nil);
        let mut cell = object.attrib();
        while cell.kind() == SexpType::Pairlist {
            let tag = cell.tag();
            if tag == name {
                names = cell.car();
            } else if tag == R_DimSymbol.get() {
                dim = cell.car();
            } else if tag == R_DimNamesSymbol.get() {
                dimnames = cell.car();
            }
            cell = cell.cdr();
        }
        // A one-dimensional array reports its only dimnames as its names, as `get_attrib` does.
        if dim.kind() == SexpType::Integer
            && dim.length() == 1
            && dimnames.kind() == SexpType::List
            && dimnames.length() >= 1
        {
            if dim.is_altrep() || dimnames.is_altrep() {
                return None;
            }
            return Some(Reachable(dimnames.slice::<Sexp>()[0]));
        }
        return Some(Reachable(names));
    }
    let mut cell = object.attrib();
    while cell.kind() == SexpType::Pairlist {
        if cell.tag() == name {
            let value = cell.car();
            // Compact row names expand into a fresh vector on the slow path.
            if name == R_RowNamesSymbol.get()
                && value.kind() == SexpType::Integer
                && (value.is_altrep() || value.length() == 2)
            {
                return None;
            }
            return Some(Reachable(value));
        }
        cell = cell.cdr();
    }
    Some(Reachable(nil))
}

/// `Rf_setAttrib`'s direct path for a symbol name and a value that needs no coercion. It
/// declines, before changing anything, whenever [`set_attrib`] would convert, check further or
/// raise, so both paths leave the same attributes behind.
#[inline(always)]
unsafe fn set_attrib_direct(
    runtime: &mut Runtime,
    object: Sexp,
    name: Sexp,
    value: Sexp,
) -> Option<Reachable> {
    let nil = runtime.nil();
    let kind = object.kind();
    if object == nil
        || name.kind() != SexpType::Symbol
        || kind == SexpType::Char
        || interp::records::is_native(object)
    {
        return None;
    }
    if value == nil {
        if name == R_NamesSymbol.get()
            && matches!(
                kind,
                SexpType::Pairlist | SexpType::Language | SexpType::Dots
            )
        {
            return None;
        }
        remove_attribute(object, name);
        if name == R_ClassSymbol.get() {
            object.set_object(false);
        }
        return Some(Reachable(value));
    }
    if name == R_NamesSymbol.get() {
        // Names that already fit the vector exactly; padding and coercion take the slow path.
        if !kind.is_vector()
            || object.is_altrep()
            || value.kind() != SexpType::String
            || value.is_object()
            || value.is_altrep()
            || value.length() != object.length()
        {
            return None;
        }
        attach(runtime, object, name, value)?;
        return Some(Reachable(value));
    }
    if name == R_DimSymbol.get() {
        return dim_direct(runtime, object, value);
    }
    if name == R_DimNamesSymbol.get() {
        return dimnames_direct(runtime, object, value);
    }
    if name == R_ClassSymbol.get() {
        if value.kind() != SexpType::String || value.is_altrep() || value.length() == 0 {
            return None;
        }
        if kind != SexpType::Integer
            && value
                .slice::<Sexp>()
                .iter()
                .any(|class| class.bytes() == b"factor")
        {
            return None;
        }
        attach(runtime, object, name, value)?;
        object.set_object(true);
        return Some(Reachable(value));
    }
    if name == R_RowNamesSymbol.get() {
        return None;
    }
    attach(runtime, object, name, value)?;
    Some(Reachable(value))
}

/// `dim<-` for a plain integer vector of valid extents. GNU R installs such a value itself
/// rather than a copy and marks it immutable, and so does this path.
#[inline(always)]
unsafe fn dim_direct(runtime: &mut Runtime, object: Sexp, value: Sexp) -> Option<Reachable> {
    if !object.kind().is_vector()
        || object.is_altrep()
        || value.kind() != SexpType::Integer
        || value.is_altrep()
        || value.attrib() != runtime.nil()
        || value == object
    {
        return None;
    }
    let extents = value.slice::<i32>();
    if extents.is_empty() {
        return None;
    }
    let mut product = 1i64;
    for &extent in extents {
        // `NA_INTEGER` is negative, so this also declines missing extents.
        if extent < 0 {
            return None;
        }
        product = product.saturating_mul(extent as i64);
    }
    if product != object.length() as i64 {
        return None;
    }
    attach(runtime, object, R_DimSymbol.get(), value)?;
    // New extents invalidate the dimnames. GNU R's `dimgets` keeps the names, which only the
    // R-level `dim<-` drops.
    let dimnames = R_DimNamesSymbol.get();
    let mut previous: Option<Sexp> = None;
    let mut cell = object.attrib();
    while cell.kind() == SexpType::Pairlist {
        let next = cell.cdr();
        if cell.tag() == dimnames {
            match previous {
                Some(previous) => runtime.heap.set_cdr(previous, next),
                None => runtime.heap.set_attrib(object, next),
            }
        } else {
            previous = Some(cell);
        }
        cell = next;
    }
    value.mark_not_mutable();
    Some(Reachable(value))
}

/// `dimnames<-` for a list without attributes whose components are missing, empty, or plain
/// character vectors that match their extents. It stores a fresh list, as the interpreter's
/// `dimnames<-` does, so native code that later writes into its own list changes nothing.
#[inline(always)]
unsafe fn dimnames_direct(runtime: &mut Runtime, object: Sexp, value: Sexp) -> Option<Reachable> {
    let nil = runtime.nil();
    if value.kind() != SexpType::List
        || value.is_altrep()
        || value.attrib() != nil
        || value.length() == 0
        || object.is_altrep()
    {
        return None;
    }
    let dim = raw_attribute(object, R_DimSymbol.get());
    if dim.kind() != SexpType::Integer || dim.is_altrep() {
        return None;
    }
    let extents = dim.slice::<i32>();
    let components = value.slice::<Sexp>();
    if components.len() > extents.len() {
        return None;
    }
    for (&component, &extent) in components.iter().zip(extents) {
        if component == nil {
            continue;
        }
        if component.kind() != SexpType::String
            || component.is_object()
            || component.is_altrep()
            || (component.length() != 0 && component.length() != extent.max(0) as isize)
        {
            return None;
        }
    }
    // An unreferenced list of the right length is installed itself, as GNU R's `dimnamesgets`
    // does, so C code that sets the attribute and then fills the list sees its writes kept.
    if components.len() == extents.len() && value.refcount() == 0 {
        for index in 0..components.len() {
            let component = value.slice::<Sexp>()[index];
            if component != nil && component.length() == 0 {
                runtime.heap.set_element(value, index, nil);
            }
        }
        let mark = runtime.heap.handle_mark();
        runtime.heap.root(value);
        let attached = attach(runtime, object, R_DimNamesSymbol.get(), value);
        runtime.heap.release_handles(mark);
        return attached.map(|()| Reachable(value));
    }
    let mark = runtime.heap.handle_mark();
    runtime.heap.root(object);
    runtime.heap.root(value);
    let attached = runtime
        .heap
        .alloc_vector(SexpType::List, extents.len() as isize)
        .ok()
        .and_then(|stored| {
            runtime.heap.root(stored);
            for (index, &component) in value.slice::<Sexp>().iter().enumerate() {
                if component != nil && component.length() != 0 {
                    runtime.heap.set_element(stored, index, component);
                }
            }
            attach(runtime, object, R_DimNamesSymbol.get(), stored)?;
            Some(stored)
        });
    runtime.heap.release_handles(mark);
    attached.map(Reachable)
}

/// Replaces or appends the attribute `name`, as [`install_attribute`] does. The only step that
/// can fail is the allocation of a new cell, which comes before any change, so a `None` leaves
/// `object` untouched.
#[inline(always)]
unsafe fn attach(runtime: &mut Runtime, object: Sexp, name: Sexp, value: Sexp) -> Option<()> {
    let mut cell = object.attrib();
    let mut last = None;
    while cell.kind() == SexpType::Pairlist {
        if cell.tag() == name {
            runtime.heap.set_car(cell, value);
            return Some(());
        }
        last = Some(cell);
        cell = cell.cdr();
    }
    let nil = runtime.nil();
    let mark = runtime.heap.handle_mark();
    runtime.heap.root(object);
    let new_cell = runtime
        .heap
        .alloc_triple(SexpType::Pairlist, value, nil, name);
    runtime.heap.release_handles(mark);
    let new_cell = new_cell.ok()?;
    match last {
        Some(last) => runtime.heap.set_cdr(last, new_cell),
        None => runtime.heap.set_attrib(object, new_cell),
    }
    Some(())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn Rf_getAttrib(object: Sexp, name: Sexp) -> Sexp {
    direct(
        |_| get_attrib_direct(object, name),
        || get_attrib(object, name),
    )
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn Rf_setAttrib(object: Sexp, name: Sexp, value: Sexp) -> Sexp {
    direct(
        |runtime| set_attrib_direct(runtime, object, name, value),
        || set_attrib(object, name, value),
    )
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn Rf_classgets(object: Sexp, value: Sexp) -> Sexp {
    direct(
        |runtime| gets_direct(runtime, object, R_ClassSymbol.get(), value),
        || class_gets(object, value),
    )
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn Rf_namesgets(object: Sexp, value: Sexp) -> Sexp {
    direct(
        |runtime| {
            gets_direct(runtime, object, R_NamesSymbol.get(), value).map(|_| Reachable(object))
        },
        || {
            names_gets(object, value)?;
            Ok(object)
        },
    )
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn Rf_dimgets(object: Sexp, value: Sexp) -> Sexp {
    direct(
        |runtime| gets_direct(runtime, object, R_DimSymbol.get(), value).map(|_| Reachable(object)),
        || {
            dim_gets(object, value)?;
            Ok(object)
        },
    )
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn Rf_dimnamesgets(object: Sexp, value: Sexp) -> Sexp {
    direct(
        |runtime| {
            gets_direct(runtime, object, R_DimNamesSymbol.get(), value).map(|_| Reachable(object))
        },
        || {
            dimnames_gets(object, value)?;
            Ok(object)
        },
    )
}

/// The `*gets` setters are `setAttrib` with a fixed name except for a `NULL` value, which
/// `setAttrib` treats as removal and the setters do not, so only a non-`NULL` value shares
/// [`set_attrib_direct`]. The object is the caller's argument, so returning it hands out
/// nothing new.
#[inline(always)]
unsafe fn gets_direct(
    runtime: &mut Runtime,
    object: Sexp,
    name: Sexp,
    value: Sexp,
) -> Option<Reachable> {
    if value == runtime.nil() {
        return None;
    }
    set_attrib_direct(runtime, object, name, value)
}

/// `Rf_GetRowNames`: the first element of a `dimnames` list.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn Rf_GetRowNames(dimnames: Sexp) -> Sexp {
    enter(|| {
        if dimnames == runtime().nil() {
            return Ok(dimnames);
        }
        crate::vectors::sexp_elt(dimnames, 0)
    })
}

/// `Rf_copyMostAttrib`: every attribute except `names`, `dim` and `dimnames`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn Rf_copyMostAttrib(from: Sexp, to: Sexp) {
    enter(|| {
        let runtime = runtime();
        if to == runtime.nil() {
            return Err(error("attempt to set an attribute on NULL"));
        }
        let mut cell = from.attrib();
        while cell.kind() == SexpType::Pairlist {
            let tag = cell.tag();
            if tag != R_NamesSymbol.get()
                && tag != R_DimSymbol.get()
                && tag != R_DimNamesSymbol.get()
            {
                install_attribute(to, tag, cell.car())?;
            }
            cell = cell.cdr();
        }
        to.set_object(from.is_object());
        to.set_gp_bits(gp::S4_OBJECT, from.has_gp(gp::S4_OBJECT));
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn Rf_inherits(object: Sexp, class: *const c_char) -> Rboolean {
    direct(
        |_| inherits_direct(object, c_bytes(class)).map(|found| found as Rboolean),
        || Ok(inherits_bytes(object, c_bytes(class))? as Rboolean),
    )
}

/// `Rf_inherits`'s direct path, which compares the class names' bytes in place.
#[inline(always)]
unsafe fn inherits_direct(object: Sexp, class: &[u8]) -> Option<bool> {
    if !object.is_object() {
        return Some(false);
    }
    let classes = raw_attribute(object, R_ClassSymbol.get());
    if classes.kind() != SexpType::String {
        return Some(false);
    }
    if classes.is_altrep() {
        return None;
    }
    Some(
        classes
            .slice::<Sexp>()
            .iter()
            .any(|name| name.bytes() == class),
    )
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ATTRIB(object: Sexp) -> Sexp {
    visible_attributes(object)
}

/// The attribute pairlist native code sees. A promise's attribute slot holds its compiled code,
/// which GNU R keeps in `PRCODE` instead, so a promise has none.
pub unsafe fn visible_attributes(object: Sexp) -> Sexp {
    if object.kind() == SexpType::Promise {
        return runtime().heap.known().nil;
    }
    object.attrib()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn SET_ATTRIB(object: Sexp, value: Sexp) {
    enter(|| {
        crate::vectors::refuse_native(object)?;
        if !matches!(value.kind(), SexpType::Nil | SexpType::Pairlist) {
            return Err(error(format!(
                "value of 'SET_ATTRIB' must be a pairlist or NULL, not a '{}'",
                value.kind().name()
            )));
        }
        runtime().heap.set_attrib(object, value);
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ANY_ATTRIB(object: Sexp) -> c_int {
    (visible_attributes(object) != runtime().nil()) as c_int
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn CLEAR_ATTRIB(object: Sexp) {
    let runtime = runtime();
    runtime.heap.set_attrib(object, runtime.nil());
    object.set_object(false);
    object.set_gp_bits(gp::S4_OBJECT, false);
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn OBJECT(object: Sexp) -> c_int {
    object.is_object() as c_int
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn SET_OBJECT(object: Sexp, value: c_int) {
    object.set_object(value != 0);
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn IS_S4_OBJECT(object: Sexp) -> c_int {
    object.has_gp(gp::S4_OBJECT) as c_int
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn SET_S4_OBJECT(object: Sexp) {
    object.set_gp_bits(gp::S4_OBJECT, true);
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn UNSET_S4_OBJECT(object: Sexp) {
    object.set_gp_bits(gp::S4_OBJECT, false);
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn LEVELS(object: Sexp) -> c_int {
    // Packages built against GNU R before 4.6, data.table among them, test a vector's growable
    // bit by reading `LEVELS(x) & GROWABLE_MASK` directly.
    let growable = object.kind().is_vector()
        && object.kind() != SexpType::Char
        && runtime().heap.is_resizable(object);
    let levels = if object.kind() == SexpType::Promise {
        object.gp() & PROMISE_LEVELS
    } else {
        object.gp()
    };
    (levels | if growable { gp::GROWABLE } else { 0 }) as c_int
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn SETLEVELS(object: Sexp, value: c_int) -> c_int {
    // Lookups and compiled code rely on ry's own marks, which share the word with GNU R's bits.
    let settable = match object.kind() {
        SexpType::Promise => PROMISE_LEVELS,
        SexpType::Symbol => !(gp::WATCHED | gp::BOUND_ELSEWHERE | gp::DISPATCH_VARIABLE),
        SexpType::Binding => !gp::WATCHED,
        // The formals or the body of a typed function.
        SexpType::Pairlist | SexpType::Language => !gp::TYPED_DEFINITION,
        SexpType::Environment => gp::FRAME_LOCKED,
        _ => u16::MAX,
    };
    object.set_gp((value as u16 & settable) | (object.gp() & !settable));
    value
}

/// The bits of a promise's gp that GNU R defines, its `PRSEEN`; ry keeps its own marks of a
/// promise above them, which native code neither sees nor writes.
const PROMISE_LEVELS: u16 = interp::eval::PROMISE_SEEN | interp::eval::PROMISE_INTERRUPTED;

/// Since R 4.0, `NAMED` reports the reference count.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn NAMED(object: Sexp) -> c_int {
    object.refcount() as c_int
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn REFCNT(object: Sexp) -> c_int {
    object.refcount() as c_int
}

/// The function forms of the `Rinternals.h` macros, which packages call when built without
/// `USE_RINTERNALS`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn MAYBE_SHARED(object: Sexp) -> c_int {
    c_int::from(object.refcount() > 1)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn NO_REFERENCES(object: Sexp) -> c_int {
    c_int::from(object.refcount() == 0)
}

/// A no-op since R 4.0, where reference counts replaced `NAMED`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn SET_NAMED(_object: Sexp, _value: c_int) {}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn MARK_NOT_MUTABLE(object: Sexp) {
    object.mark_not_mutable();
}

/// The attribute names in storage order, as symbols. Pairlists have their tags as names.
unsafe fn attribute_names(object: Sexp) -> Vec<Sexp> {
    let mut names = Vec::new();
    let mut cell = object.attrib();
    while cell.kind() == SexpType::Pairlist {
        names.push(cell.tag());
        cell = cell.cdr();
    }
    names
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn R_getAttribCount(object: Sexp) -> crate::R_xlen_t {
    enter(|| Ok(attribute_names(object).len() as crate::R_xlen_t))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn R_getAttribNames(object: Sexp) -> Sexp {
    enter(|| {
        let names = attribute_names(object);
        let runtime = runtime();
        let result = runtime
            .heap
            .alloc_vector(SexpType::String, names.len() as isize)?;
        for (index, name) in names.into_iter().enumerate() {
            runtime.heap.set_element(result, index, name.car());
        }
        Ok(result)
    })
}

/// `R_getAttributes(x)`: the attributes as a named list, as `attributes(x)` returns them, with
/// compact row names expanded.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn R_getAttributes(object: Sexp) -> Sexp {
    enter(|| {
        let names = attribute_names(object);
        let runtime = runtime();
        if names.is_empty() {
            return Ok(runtime.nil());
        }
        let result = runtime
            .heap
            .alloc_vector(SexpType::List, names.len() as isize)?;
        runtime.heap.root(result);
        let labels = runtime
            .heap
            .alloc_vector(SexpType::String, names.len() as isize)?;
        runtime.heap.root(labels);
        for (index, &name) in names.iter().enumerate() {
            let value = get_attrib(object, name)?;
            runtime.heap.set_element(result, index, value);
            runtime.heap.set_element(labels, index, name.car());
        }
        install_attribute(result, R_NamesSymbol.get(), labels)?;
        Ok(result)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn R_hasAttrib(object: Sexp, name: Sexp) -> bool {
    enter(|| {
        let symbol = attribute_symbol(name)?;
        Ok(raw_attribute(object, symbol).kind() != SexpType::Nil)
    })
}

/// The row count R reports for `x`: a data frame's row names, a matrix's first dimension, or a
/// vector's length.
unsafe fn row_count(object: Sexp) -> ApiResult<crate::R_xlen_t> {
    if inherits(object, "data.frame")? {
        let row_names = get_attrib(object, R_RowNamesSymbol.get())?;
        return xlength(row_names);
    }
    let dim = raw_attribute(object, R_DimSymbol.get());
    if dim.kind() == SexpType::Integer && dim.length() >= 1 {
        return Ok(integers(dim)?[0] as crate::R_xlen_t);
    }
    generic_length(object)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn R_nrow(object: Sexp) -> crate::R_xlen_t {
    enter(|| row_count(object))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn R_ncol(object: Sexp) -> crate::R_xlen_t {
    enter(|| {
        if inherits(object, "data.frame")? {
            return generic_length(object);
        }
        let dim = raw_attribute(object, R_DimSymbol.get());
        if dim.kind() == SexpType::Integer && dim.length() >= 2 {
            return Ok(integers(dim)?[1] as crate::R_xlen_t);
        }
        Ok(1)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn Rf_nlevels(factor: Sexp) -> c_int {
    enter(|| {
        let levels = get_attrib(factor, crate::globals::R_LevelsSymbol.get())?;
        Ok(if levels.kind() == SexpType::Nil {
            0
        } else {
            xlength(levels)? as c_int
        })
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn Rf_GetColNames(dimnames: Sexp) -> Sexp {
    enter(|| dimnames_element(dimnames, 1))
}

unsafe fn dimnames_element(dimnames: Sexp, index: usize) -> ApiResult<Sexp> {
    if dimnames.kind() == SexpType::List && dimnames.length() as usize > index {
        Ok(dimnames.element(index))
    } else {
        Ok(runtime().nil())
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn Rf_GetArrayDimnames(object: Sexp) -> Sexp {
    enter(|| get_attrib(object, R_DimNamesSymbol.get()))
}

/// `Rf_GetMatrixDimnames(x, rl, cl, rn, cn)`: the row and column names of a matrix, and the
/// names of the dimnames themselves as C strings (or null).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn Rf_GetMatrixDimnames(
    object: Sexp,
    row_labels: *mut Sexp,
    column_labels: *mut Sexp,
    row_title: *mut *const c_char,
    column_title: *mut *const c_char,
) {
    enter(|| {
        let dimnames = get_attrib(object, R_DimNamesSymbol.get())?;
        let nil = runtime().nil();
        *row_labels = nil;
        *column_labels = nil;
        *row_title = std::ptr::null();
        *column_title = std::ptr::null();
        if dimnames.kind() != SexpType::List || dimnames.length() < 2 {
            return Ok(());
        }
        *row_labels = dimnames.element(0);
        *column_labels = dimnames.element(1);
        let names = raw_attribute(dimnames, R_NamesSymbol.get());
        if names.kind() == SexpType::String && names.length() >= 2 {
            *row_title = crate::strings::arena_c_string(names.element(0).bytes())?;
            *column_title = crate::strings::arena_c_string(names.element(1).bytes())?;
        }
        Ok(())
    })
}
