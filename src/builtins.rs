//! Compact embedded signatures for the most commonly used JDK APIs.
//! They are written as small Java 25 stubs and parsed once with the same
//! semantic model used for user code, so no JVM or JDK installation is needed.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, RwLock};

use crate::archive::Archive;
use crate::classfile::parse_class;
use crate::java::SymbolKind;
use crate::jimage::JImage;
use crate::model::{MemberType, SemanticModel, split_type_display, substitute_type};
use crate::project::ProjectConfig;

pub struct BuiltinType {
    pub name: String,
    pub package: String,
    pub kind: SymbolKind,
    pub detail: String,
    pub supertypes: Vec<String>,
    /// Rendered supertypes including generic arguments.
    pub supertypes_full: Vec<String>,
    pub supertypes_qualified: Vec<String>,
    pub type_params: Vec<String>,
    pub type_param_bounds: Vec<Vec<String>>,
    pub type_param_bounds_qualified: Vec<Vec<String>>,
    pub members: Vec<MemberType>,
    pub is_final: bool,
    pub is_abstract: bool,
    pub is_sealed: bool,
    pub is_non_sealed: bool,
    pub permits: Vec<String>,
}

#[derive(Clone)]
enum ClassLocation {
    Archive { archive: PathBuf, entry: String },
    JImage { entry: String },
    File(PathBuf),
}

#[derive(Default)]
struct ExternalState {
    jars: Vec<PathBuf>,
    class_dirs: Vec<PathBuf>,
    jmods_dir: Option<PathBuf>,
    jmod_paths: Option<Vec<PathBuf>>,
    rt_jars: Vec<PathBuf>,
    modules_image: Option<PathBuf>,
    archives: HashMap<PathBuf, Archive>,
    failed_archives: HashSet<PathBuf>,
    jimage: Option<JImage>,
    failed_jimage: bool,
    cache: HashMap<String, Arc<BuiltinType>>,
    simple_cache: HashMap<String, Arc<BuiltinType>>,
    package_archives: Option<HashMap<String, Vec<PathBuf>>>,
    missing_fqns: HashSet<String>,
    missing_simple: HashSet<String>,
    simple_index: Option<HashMap<String, ClassLocation>>,
}

impl ExternalState {
    fn is_empty(&self) -> bool {
        self.jars.is_empty()
            && self.class_dirs.is_empty()
            && self.jmods_dir.is_none()
            && self.rt_jars.is_empty()
            && self.modules_image.is_none()
    }
}

#[derive(Default)]
pub struct BuiltinIndex {
    types: Vec<Arc<BuiltinType>>,
    by_name: HashMap<String, usize>,
    by_fqn: HashMap<String, usize>,
    external: RwLock<ExternalState>,
}

const JAVA_LANG_SOURCE: &str = r#"
package java.lang;

interface CharSequence {
    int length();
    char charAt(int index);
    CharSequence subSequence(int start, int end);
    String toString();
}

interface Appendable {
    Appendable append(CharSequence csq);
    Appendable append(CharSequence csq, int start, int end);
    Appendable append(char c);
}

interface Comparable<T> {
    int compareTo(T other);
}

interface Iterable<T> {
    Iterator<T> iterator();
    void forEach(Consumer<? super T> action);
}

@interface Override {
}

@interface Deprecated {
}

@interface FunctionalInterface {
}

@interface SafeVarargs {
}

@interface SuppressWarnings {
    String[] value();
}

interface Runnable {
    void run();
}

interface AutoCloseable {
    void close() throws Exception;
}

class Record {
    public boolean equals(Object obj) { return false; }
    public int hashCode() { return 0; }
    public String toString() { return ""; }
}

class Object {
    public String toString() { return ""; }
    public int hashCode() { return 0; }
    public boolean equals(Object obj) { return false; }
    public Class getClass() { return null; }
}

final class Class implements Type, AnnotatedElement {
    public String getName() { return ""; }
    public String getSimpleName() { return ""; }
    public boolean isInterface() { return false; }
}

final class String implements CharSequence, Comparable<String> {
    public int length() { return 0; }
    public boolean isEmpty() { return false; }
    public boolean isBlank() { return false; }
    public char charAt(int index) { return 'a'; }
    public String substring(int beginIndex) { return ""; }
    public String substring(int beginIndex, int endIndex) { return ""; }
    public boolean equals(Object obj) { return false; }
    public boolean equalsIgnoreCase(String anotherString) { return false; }
    public boolean contains(CharSequence s) { return false; }
    public boolean startsWith(String prefix) { return false; }
    public boolean endsWith(String suffix) { return false; }
    public int indexOf(String str) { return 0; }
    public int lastIndexOf(String str) { return 0; }
    public String toLowerCase() { return ""; }
    public String toUpperCase() { return ""; }
    public String trim() { return ""; }
    public String strip() { return ""; }
    public String replace(CharSequence target, CharSequence replacement) { return ""; }
    public String replaceAll(String regex, String replacement) { return ""; }
    public String[] split(String regex) { return null; }
    public String concat(String str) { return ""; }
    public String repeat(int count) { return ""; }
    public boolean matches(String regex) { return false; }
    public int compareTo(String anotherString) { return 0; }
    public String toString() { return ""; }
    public static String valueOf(Object obj) { return ""; }
    public static String format(String format, Object... args) { return ""; }
    public static String join(CharSequence delimiter, CharSequence... elements) { return ""; }
}

final class StringBuilder implements CharSequence, Appendable {
    public StringBuilder append(String str) { return this; }
    public StringBuilder append(int value) { return this; }
    public StringBuilder append(long value) { return this; }
    public StringBuilder append(boolean value) { return this; }
    public StringBuilder append(char value) { return this; }
    public StringBuilder append(float value) { return this; }
    public StringBuilder append(double value) { return this; }
    public StringBuilder append(char[] value) { return this; }
    public StringBuilder append(CharSequence value) { return this; }
    public StringBuilder append(CharSequence value, int start, int end) { return this; }
    public StringBuilder append(Object obj) { return this; }
    public StringBuilder insert(int offset, String str) { return this; }
    public StringBuilder delete(int start, int end) { return this; }
    public StringBuilder reverse() { return this; }
    public int length() { return 0; }
    public char charAt(int index) { return 'a'; }
    public CharSequence subSequence(int start, int end) { return ""; }
    public String toString() { return ""; }
}

class Number implements java.io.Serializable {
    public abstract int intValue();
    public abstract long longValue();
    public abstract float floatValue();
    public abstract double doubleValue();
    public byte byteValue() { return 0; }
    public short shortValue() { return 0; }
}

final class Integer extends Number implements Comparable<Integer> {
    public static final int MAX_VALUE = 2147483647;
    public static final int MIN_VALUE = -2147483648;
    public static int parseInt(String s) { return 0; }
    public static Integer valueOf(int value) { return null; }
    public static Integer valueOf(String s) { return null; }
    public static String toString(int value) { return ""; }
    public static int compare(int x, int y) { return 0; }
    public int intValue() { return 0; }
    public int compareTo(Integer other) { return 0; }
}

final class Long extends Number implements Comparable<Long> {
    public static final long MAX_VALUE = 9223372036854775807L;
    public static final long MIN_VALUE = -9223372036854775808L;
    public static long parseLong(String s) { return 0L; }
    public static Long valueOf(long value) { return null; }
    public static String toString(long value) { return ""; }
    public long longValue() { return 0L; }
    public int compareTo(Long other) { return 0; }
}

final class Double extends Number implements Comparable<Double> {
    public static double parseDouble(String s) { return 0.0; }
    public static Double valueOf(double value) { return null; }
    public static String toString(double value) { return ""; }
    public double doubleValue() { return 0.0; }
    public int compareTo(Double other) { return 0; }
}

final class Float extends Number implements Comparable<Float> {
    public static float parseFloat(String s) { return 0.0f; }
    public static Float valueOf(float value) { return null; }
    public float floatValue() { return 0.0f; }
    public int compareTo(Float other) { return 0; }
}

final class Boolean implements Comparable<Boolean> {
    public static final Boolean TRUE = null;
    public static final Boolean FALSE = null;
    public static boolean parseBoolean(String s) { return false; }
    public static Boolean valueOf(boolean value) { return null; }
    public static String toString(boolean value) { return ""; }
    public boolean booleanValue() { return false; }
    public int compareTo(Boolean other) { return 0; }
}

final class Character implements Comparable<Character> {
    public static boolean isDigit(char ch) { return false; }
    public static boolean isLetter(char ch) { return false; }
    public static boolean isWhitespace(char ch) { return false; }
    public static char toLowerCase(char ch) { return ch; }
    public static char toUpperCase(char ch) { return ch; }
    public char charValue() { return 'a'; }
    public int compareTo(Character other) { return 0; }
}

final class Math {
    public static final double PI = 3.141592653589793;
    public static final double E = 2.718281828459045;
    public static int abs(int a) { return a; }
    public static long abs(long a) { return a; }
    public static double abs(double a) { return a; }
    public static int max(int a, int b) { return a; }
    public static int min(int a, int b) { return a; }
    public static long max(long a, long b) { return a; }
    public static long min(long a, long b) { return a; }
    public static double max(double a, double b) { return a; }
    public static double min(double a, double b) { return a; }
    public static double sqrt(double a) { return a; }
    public static double pow(double a, double b) { return a; }
    public static double floor(double a) { return a; }
    public static double ceil(double a) { return a; }
    public static long round(double a) { return 0L; }
    public static double random() { return 0.0; }
}

final class System {
    public static final PrintStream out = null;
    public static final PrintStream err = null;
    public static final InputStream in = null;
    public static long currentTimeMillis() { return 0L; }
    public static long nanoTime() { return 0L; }
    public static void arraycopy(Object src, int srcPos, Object dest, int destPos, int length) { }
    public static String lineSeparator() { return ""; }
    public static String getProperty(String key) { return ""; }
    public static String getenv(String name) { return ""; }
    public static void gc() { }
    public static void exit(int status) { }
}

class StackTraceElement {
    public String getClassName() { return ""; }
    public String getMethodName() { return ""; }
    public String getFileName() { return ""; }
    public int getLineNumber() { return 0; }
}

class Throwable {
    public Throwable initCause(Throwable cause) { return this; }
    public String getMessage() { return ""; }
    public String getLocalizedMessage() { return ""; }
    public Throwable getCause() { return null; }
    public StackTraceElement[] getStackTrace() { return null; }
    public void setStackTrace(StackTraceElement[] stackTrace) { }
    public Throwable fillInStackTrace() { return this; }
    public void printStackTrace() { }
    public String toString() { return ""; }
}

class Exception extends Throwable {
}

class RuntimeException extends Exception {
}

class IllegalArgumentException extends RuntimeException {
}

class IllegalStateException extends RuntimeException {
}

class NullPointerException extends RuntimeException {
}

class UnsupportedOperationException extends RuntimeException {
}

class IndexOutOfBoundsException extends RuntimeException {
}

class NumberFormatException extends IllegalArgumentException {
}

class ArithmeticException extends RuntimeException {
}
"#;

const JAVA_IO_SOURCE: &str = r#"
package java.io;

interface Serializable {
}

interface Closeable {
    void close() throws Exception;
}

class InputStream implements Closeable {
    public int read() { return 0; }
    public void close() { }
}

class PrintStream implements Closeable {
    public void println(String x) { }
    public void println(int x) { }
    public void println(Object x) { }
    public void println() { }
    public void print(String s) { }
    public void print(int i) { }
    public void print(Object obj) { }
    public PrintStream printf(String format, Object... args) { return this; }
    public PrintStream format(String format, Object... args) { return this; }
    public void flush() { }
    public void close() { }
}
"#;

const JAVA_UTIL_SOURCE: &str = r#"
package java.util;

interface Iterator<E> {
    boolean hasNext();
    E next();
    void remove();
}

interface Collection<E> extends Iterable<E> {
    int size();
    boolean isEmpty();
    boolean contains(Object o);
    boolean add(E e);
    boolean remove(Object o);
    void clear();
    Object[] toArray();
    Iterator<E> iterator();
    Stream<E> stream();
    Stream<E> parallelStream();
}

interface List<E> extends Collection<E> {
    int size();
    boolean isEmpty();
    E get(int index);
    E set(int index, E element);
    boolean add(E e);
    void add(int index, E element);
    E remove(int index);
    boolean remove(Object o);
    void clear();
    boolean contains(Object o);
    int indexOf(Object o);
    int lastIndexOf(Object o);
    List<E> subList(int fromIndex, int toIndex);
    void sort(Comparator<? super E> c);
    Object[] toArray();
    Iterator<E> iterator();
    static List of(Object... items) { return null; }
    static List copyOf(Collection c) { return null; }
}

interface Set<E> extends Collection<E> {
    int size();
    boolean isEmpty();
    boolean contains(Object o);
    boolean add(E e);
    boolean remove(Object o);
    void clear();
    Iterator<E> iterator();
}

interface Map<K, V> {
    int size();
    boolean isEmpty();
    V get(Object key);
    V put(K key, V value);
    V remove(Object key);
    boolean containsKey(Object key);
    boolean containsValue(Object value);
    void clear();
    Set<K> keySet();
    Collection<V> values();
    Set<Map.Entry<K, V>> entrySet();
    void forEach(BiConsumer<? super K, ? super V> action);
    V getOrDefault(Object key, V defaultValue);
    V putIfAbsent(K key, V value);
}

interface Entry<K, V> {
    K getKey();
    V getValue();
    V setValue(V value);
}

interface Comparator<T> {
    int compare(T o1, T o2);
}

interface Queue<E> extends Collection<E> {
    boolean offer(E e);
    E poll();
    E peek();
    E remove();
    E element();
}

interface Deque<E> extends Queue<E> {
    void addFirst(E e);
    void addLast(E e);
    E getFirst();
    E getLast();
    E removeFirst();
    E removeLast();
}

interface Optional<T> {
    static Optional of(Object value);
    static Optional ofNullable(Object value);
    static Optional empty();
    T get();
    boolean isPresent();
    boolean isEmpty();
    T orElse(T other);
    T orElseGet(Supplier<? extends T> supplier);
    Optional<T> filter(Predicate<? super T> predicate);
    Optional<R> map(Function<? super T, ? extends R> mapper);
    void ifPresent(Consumer<? super T> action);
}

class AbstractCollection<E> implements Collection<E> {
    public int size() { return 0; }
    public boolean isEmpty() { return false; }
    public boolean contains(Object o) { return false; }
    public boolean add(E e) { return false; }
    public boolean remove(Object o) { return false; }
    public void clear() { }
    public Object[] toArray() { return null; }
    public Iterator<E> iterator() { return null; }
}

class AbstractList<E> extends AbstractCollection<E> implements List<E> {
    public E get(int index) { return null; }
    public E set(int index, E element) { return null; }
    public boolean add(E e) { return false; }
    public void add(int index, E element) { }
    public E remove(int index) { return null; }
    public int indexOf(Object o) { return 0; }
    public int lastIndexOf(Object o) { return 0; }
    public List<E> subList(int fromIndex, int toIndex) { return null; }
    public void sort(Comparator<? super E> c) { }
}

class ArrayList<E> extends AbstractList<E> implements List<E> {
    public ArrayList() { }
    public ArrayList(int initialCapacity) { }
    public ArrayList(Collection<? extends E> c) { }
    public int size() { return 0; }
    public boolean isEmpty() { return false; }
    public E get(int index) { return null; }
    public E set(int index, E element) { return null; }
    public boolean add(E e) { return false; }
    public void add(int index, E element) { }
    public E remove(int index) { return null; }
    public boolean remove(Object o) { return false; }
    public void clear() { }
    public boolean contains(Object o) { return false; }
    public Iterator<E> iterator() { return null; }
    public void sort(Comparator<? super E> c) { }
}

class LinkedList<E> extends AbstractList<E> implements List<E>, Deque<E> {
    public LinkedList() { }
    public void addFirst(E e) { }
    public void addLast(E e) { }
    public E getFirst() { return null; }
    public E getLast() { return null; }
    public E removeFirst() { return null; }
    public E removeLast() { return null; }
    public boolean offer(E e) { return false; }
    public E poll() { return null; }
    public E peek() { return null; }
}

class AbstractSet<E> extends AbstractCollection<E> implements Set<E> {
}

class HashSet<E> extends AbstractSet<E> implements Set<E> {
    public HashSet() { }
    public HashSet(Collection<? extends E> c) { }
    public int size() { return 0; }
    public boolean isEmpty() { return false; }
    public boolean contains(Object o) { return false; }
    public boolean add(E e) { return false; }
    public boolean remove(Object o) { return false; }
    public void clear() { }
    public Iterator<E> iterator() { return null; }
}

class LinkedHashSet<E> extends HashSet<E> {
    public LinkedHashSet() { }
}

class HashMap<K, V> implements Map<K, V> {
    public HashMap() { }
    public HashMap(int initialCapacity) { }
    public int size() { return 0; }
    public boolean isEmpty() { return false; }
    public V get(Object key) { return null; }
    public V put(K key, V value) { return null; }
    public V remove(Object key) { return null; }
    public boolean containsKey(Object key) { return false; }
    public boolean containsValue(Object value) { return false; }
    public void clear() { }
    public Set<K> keySet() { return null; }
    public Collection<V> values() { return null; }
    public Set<Map.Entry<K, V>> entrySet() { return null; }
    public void forEach(BiConsumer<? super K, ? super V> action) { }
    public V getOrDefault(Object key, V defaultValue) { return defaultValue; }
    public V putIfAbsent(K key, V value) { return null; }
}

class LinkedHashMap<K, V> extends HashMap<K, V> {
    public LinkedHashMap() { }
}

class ArrayDeque<E> implements Deque<E> {
    public ArrayDeque() { }
    public void addFirst(E e) { }
    public void addLast(E e) { }
    public E getFirst() { return null; }
    public E getLast() { return null; }
    public E removeFirst() { return null; }
    public E removeLast() { return null; }
    public boolean offer(E e) { return false; }
    public E poll() { return null; }
    public E peek() { return null; }
    public int size() { return 0; }
    public boolean isEmpty() { return false; }
    public boolean contains(Object o) { return false; }
    public boolean add(E e) { return false; }
    public boolean remove(Object o) { return false; }
    public void clear() { }
    public Iterator<E> iterator() { return null; }
}

final class Objects {
    public static boolean equals(Object a, Object b) { return false; }
    public static int hash(Object... values) { return 0; }
    public static int hashCode(Object o) { return 0; }
    public static Object requireNonNull(Object obj) { return obj; }
    public static String toString(Object o) { return ""; }
    public static boolean isNull(Object obj) { return false; }
    public static boolean nonNull(Object obj) { return false; }
}

final class Arrays {
    public static List asList(Object... a) { return null; }
    public static String toString(Object[] a) { return ""; }
    public static void sort(Object[] a) { }
    public static int hashCode(Object[] a) { return 0; }
    public static boolean equals(Object[] a, Object[] a2) { return false; }
    public static int compare(int[] a, int[] b) { return 0; }
}

final class Collections {
    public static List emptyList() { return null; }
    public static List singletonList(Object o) { return null; }
    public static void sort(List list) { }
    public static void reverse(List list) { }
    public static void shuffle(List list) { }
    public static int frequency(Collection c, Object o) { return 0; }
    public static <T extends Comparable<? super T>> T max(Collection<? extends T> coll) { return null; }
    public static <T extends Comparable<? super T>> T min(Collection<? extends T> coll) { return null; }
}
"#;

const JAVA_UTIL_FUNCTION_SOURCE: &str = r#"
package java.util.function;

interface BiConsumer<T, U> {
    void accept(T t, U u);
}

interface Function<T, R> {
    R apply(T t);
}

interface Predicate<T> {
    boolean test(T t);
}

interface Supplier<T> {
    T get();
}

interface Consumer<T> {
    void accept(T t);
}
"#;

const JAVA_UTIL_STREAM_SOURCE: &str = r#"
package java.util.stream;

interface Stream<T> {
    Stream<T> filter(Predicate<? super T> predicate);
    Stream<R> map(Function<? super T, ? extends R> mapper);
    Stream<T> sorted();
    Stream<T> sorted(Comparator<? super T> comparator);
    Stream<T> distinct();
    Stream<T> limit(long maxSize);
    Stream<T> skip(long n);
    void forEach(Consumer<? super T> action);
    long count();
    List<T> toList();
    Optional<T> findFirst();
    Optional<T> findAny();
    boolean anyMatch(Predicate<? super T> predicate);
    boolean allMatch(Predicate<? super T> predicate);
    boolean noneMatch(Predicate<? super T> predicate);
    Object[] toArray();
}

interface Collector<T, A, R> {
}

final class Collectors {
    public static Collector toList() { return null; }
    public static Collector toSet() { return null; }
    public static Collector joining() { return null; }
    public static Collector joining(CharSequence delimiter) { return null; }
    public static Collector counting() { return null; }
    public static Collector summingInt(Object mapper) { return null; }
    public static Collector groupingBy(Object classifier) { return null; }
    public static Collector partitioningBy(Object predicate) { return null; }
}
"#;

const JAVA_LANG_REFLECT_SOURCE: &str = r#"
package java.lang.reflect;

interface Type {
    String getTypeName();
}

interface GenericDeclaration {
}

interface Member {
}

interface AnnotatedElement {
}

class Constructor<T> implements Member, GenericDeclaration, AnnotatedElement {
}

class Method implements Member, GenericDeclaration, AnnotatedElement {
}

class Field implements Member, AnnotatedElement {
}
"#;

const JAVA_LANG_ANNOTATION_SOURCE: &str = r#"
package java.lang.annotation;

enum RetentionPolicy {
    SOURCE,
    CLASS,
    RUNTIME
}

enum ElementType {
    TYPE,
    FIELD,
    METHOD,
    PARAMETER,
    CONSTRUCTOR,
    LOCAL_VARIABLE,
    ANNOTATION_TYPE,
    PACKAGE,
    TYPE_PARAMETER,
    TYPE_USE,
    MODULE,
    RECORD_COMPONENT
}

@interface Retention {
    RetentionPolicy value();
}

@interface Target {
    ElementType[] value();
}

@interface Documented {
}

@interface Inherited {
}

@interface Repeatable {
    Class value();
}
"#;

impl BuiltinIndex {
    pub fn load() -> Self {
        let mut index = Self::default();
        for source in [
            JAVA_LANG_SOURCE,
            JAVA_IO_SOURCE,
            JAVA_UTIL_SOURCE,
            JAVA_UTIL_FUNCTION_SOURCE,
            JAVA_UTIL_STREAM_SOURCE,
            JAVA_LANG_ANNOTATION_SOURCE,
            JAVA_LANG_REFLECT_SOURCE,
        ] {
            let Some(model) = SemanticModel::parse(source) else {
                continue;
            };
            for ty in model.types {
                let package = model.package.clone();
                let detail = format!("public {} {}", ty.kind.label(), ty.name);
                index.types.push(Arc::new(BuiltinType {
                    name: ty.name,
                    package,
                    kind: ty.kind,
                    detail,
                    supertypes: ty.supertypes,
                    supertypes_full: ty.supertypes_full.clone(),
                    supertypes_qualified: ty.supertypes_full,
                    type_params: ty.type_params,
                    type_param_bounds: ty.type_param_bounds.clone(),
                    type_param_bounds_qualified: ty.type_param_bounds,
                    members: ty.members,
                    is_final: ty.is_final,
                    is_abstract: ty.is_abstract || ty.kind == SymbolKind::Interface,
                    is_sealed: false,
                    is_non_sealed: false,
                    permits: Vec::new(),
                }));
            }
        }
        for (position, ty) in index.types.iter().enumerate() {
            index.by_name.entry(ty.name.clone()).or_insert(position);
            let fqn = if ty.package.is_empty() {
                ty.name.clone()
            } else {
                format!("{}.{}", ty.package, ty.name)
            };
            index.by_fqn.entry(fqn).or_insert(position);
        }
        // Object is the implicit root of every non-primitive class in Java.
        for ty in &mut index.types {
            if let Some(ty) = Arc::get_mut(ty)
                && ty.kind == SymbolKind::Class
                && ty.name != "Object"
                && !ty.supertypes.iter().any(|name| name == "Object")
            {
                ty.supertypes.push("Object".to_owned());
                ty.supertypes_full.push("Object".to_owned());
            }
        }
        index
    }

    pub fn find_embedded_type(&self, name: &str) -> Option<Arc<BuiltinType>> {
        let simple = name.rsplit('.').next().unwrap_or(name);
        self.by_name
            .get(name)
            .or_else(|| self.by_name.get(simple))
            .and_then(|&index| self.types.get(index))
            .cloned()
    }

    pub fn find_type(&self, name: &str) -> Option<Arc<BuiltinType>> {
        let simple = name.rsplit('.').next().unwrap_or(name);
        if let Some(found) = self
            .by_name
            .get(name)
            .and_then(|&index| self.types.get(index))
            .cloned()
        {
            return Some(found);
        }

        if name.contains('.') {
            if let Some(found) = self.external_type_by_fqn(name) {
                return Some(found);
            }
            // A nested type rendered as `Outer.Inner` has no package prefix;
            // resolve the outer type first, then look up `pkg.Outer$Inner`.
            if let Some((outer, rest)) = name.split_once('.')
                && let Some(outer_type) = self.find_type(outer)
                && !outer_type.package.is_empty()
            {
                let nested = format!("{}.{}.{}", outer_type.package, outer_type.name, rest);
                if let Some(found) = self.external_type_by_fqn(&nested) {
                    return Some(found);
                }
            }
            // Never reduce a qualified name to its last segment: another
            // class of that simple name would be the wrong type entirely.
            return None;
        }
        // Avoid building the JDK/classpath simple-name index for unrelated
        // identifiers such as local variables or fields; Java type names start
        // with an uppercase letter by convention (explicit imports still work
        // for any name via find_fqn).
        if simple
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_uppercase())
        {
            return self.external_type_by_simple(simple);
        }
        None
    }

    #[allow(dead_code)]
    pub fn find_fqn(&self, fqn: &str) -> Option<Arc<BuiltinType>> {
        if let Some(&index) = self.by_fqn.get(fqn) {
            return self.types.get(index).cloned();
        }
        self.external_type_by_fqn(fqn)
    }

    /// The type of the configured JDK/classpath for `fqn`, ignoring the embedded
    /// stubs. A stub shadows the real class in [`Self::find_fqn`], but it does not list
    /// every member of the real class.
    pub fn find_external_fqn(&self, fqn: &str) -> Option<Arc<BuiltinType>> {
        self.external_type_by_fqn(fqn)
    }

    fn trim_external_cache(state: &mut ExternalState) {
        if state.cache.len() > 1024 {
            state.cache.clear();
        }
        if state.simple_cache.len() > 1024 {
            state.simple_cache.clear();
        }
    }

    fn external_type_by_fqn(&self, fqn: &str) -> Option<Arc<BuiltinType>> {
        {
            let state = self.external.read().unwrap_or_else(|e| e.into_inner());
            if let Some(found) = state.cache.get(fqn) {
                return Some(found.clone());
            }
            if state.missing_fqns.contains(fqn) || state.is_empty() {
                return None;
            }
        }
        let mut state = self.external.write().unwrap_or_else(|e| e.into_inner());
        if let Some(found) = state.cache.get(fqn) {
            return Some(found.clone());
        }
        if state.missing_fqns.contains(fqn) {
            return None;
        }
        let loaded = load_fqn_locked(&mut state, fqn);
        if loaded.is_none() {
            if state.missing_fqns.len() > 8192 {
                state.missing_fqns.clear();
            }
            state.missing_fqns.insert(fqn.to_owned());
        } else {
            Self::trim_external_cache(&mut state);
        }
        loaded
    }

    fn external_type_by_simple(&self, simple: &str) -> Option<Arc<BuiltinType>> {
        {
            let state = self.external.read().unwrap_or_else(|e| e.into_inner());
            if let Some(found) = state.simple_cache.get(simple) {
                return Some(found.clone());
            }
            if state.missing_simple.contains(simple) || state.is_empty() {
                return None;
            }
        }
        let mut state = self.external.write().unwrap_or_else(|e| e.into_inner());
        if let Some(found) = state.simple_cache.get(simple) {
            return Some(found.clone());
        }
        if state.missing_simple.contains(simple) {
            return None;
        }
        let loaded = find_simple_locked(&mut state, simple);
        if loaded.is_none() {
            state.missing_simple.insert(simple.to_owned());
        } else {
            Self::trim_external_cache(&mut state);
        }
        loaded
    }

    /// Simple names of the embedded generic types (for raw type inspections).
    pub fn generic_type_names(&self) -> Vec<String> {
        self.types
            .iter()
            .filter(|ty| !ty.type_params.is_empty())
            .map(|ty| ty.name.clone())
            .collect()
    }

    pub fn types(&self) -> impl Iterator<Item = &BuiltinType> {
        self.types.iter().map(|ty| ty.as_ref())
    }

    pub fn package_of_type(&self, type_name: &str) -> Option<String> {
        self.find_type(type_name).map(|ty| ty.package.clone())
    }

    /// Whether a package has any indexed JDK/classpath class.
    pub fn package_exists(&self, package: &str) -> bool {
        if package.is_empty() {
            return false;
        }
        if self.types.iter().any(|ty| ty.package == package) {
            return true;
        }
        let mut state = self.external.write().unwrap_or_else(|e| e.into_inner());
        if state.is_empty() {
            return false;
        }
        let package_path = package.replace('.', "/");
        if state
            .class_dirs
            .iter()
            .any(|dir| dir.join(&package_path).is_dir())
        {
            return true;
        }
        ensure_package_archives(&mut state);
        state
            .package_archives
            .as_ref()
            .is_some_and(|index| index.contains_key(&package_path))
    }

    pub fn field_type(&self, type_name: &str, field_name: &str) -> Option<String> {
        self.members_with_inherited(type_name)
            .into_iter()
            .find(|member| member.name == field_name && member.kind == SymbolKind::Field)
            .map(|member| member.type_name)
            .filter(|type_name| !type_name.is_empty())
    }

    pub fn members_with_inherited(&self, type_name: &str) -> Vec<MemberType> {
        let mut result = Vec::new();
        let mut visited = Vec::new();
        self.collect_members(type_name, &mut visited, &mut result);
        result
    }

    /// All overloads, including inherited members.
    pub fn all_members_with_inherited(&self, type_name: &str) -> Vec<MemberType> {
        let mut result = Vec::new();
        let mut visited = Vec::new();
        self.collect_all_members(type_name, &mut visited, &mut result);
        result
    }

    /// Members of a rendered type such as `List<String>`, with generic type
    /// variables substituted, including inherited members.
    pub fn members_with_inherited_for(&self, type_display: &str) -> Vec<MemberType> {
        let mut result = Vec::new();
        let mut visited = Vec::new();
        self.collect_generic_members(type_display, &mut visited, &mut result, false);
        result
    }

    /// All overloads of a rendered type with generic type variables substituted.
    pub fn all_members_with_inherited_for(&self, type_display: &str) -> Vec<MemberType> {
        let mut result = Vec::new();
        let mut visited = Vec::new();
        self.collect_generic_members(type_display, &mut visited, &mut result, true);
        result
    }

    /// Members of the exact loaded type (own members plus inherited ones).
    pub fn all_members_of_loaded(&self, ty: &BuiltinType) -> Vec<MemberType> {
        let mut result = Vec::new();
        let mut visited = Vec::new();
        self.collect_loaded_members(ty, &mut visited, &mut result);
        result
    }

    fn collect_loaded_members(
        &self,
        ty: &BuiltinType,
        visited: &mut Vec<String>,
        out: &mut Vec<MemberType>,
    ) {
        if visited.iter().any(|name| name == &ty.name) {
            return;
        }
        visited.push(ty.name.clone());
        for member in &ty.members {
            if !out.iter().any(|existing| {
                existing.name == member.name
                    && existing.kind == member.kind
                    && existing.detail == member.detail
            }) {
                out.push(member.clone());
            }
        }
        for supertype in &ty.supertypes {
            if let Some(parent) = self.find_type(supertype) {
                self.collect_loaded_members(&parent, visited, out);
            }
        }
    }

    fn collect_generic_members(
        &self,
        type_display: &str,
        visited: &mut Vec<String>,
        out: &mut Vec<MemberType>,
        keep_overloads: bool,
    ) {
        let (_, args) = split_type_display(type_display);
        let base = crate::model::qualified_type_head(type_display);
        if base.is_empty() || visited.iter().any(|name| name == base) {
            return;
        }
        visited.push(base.to_owned());
        let Some(ty) = self.find_type(base) else {
            return;
        };
        let mut substitutions = HashMap::new();
        for (param, arg) in ty.type_params.iter().zip(args.iter()) {
            substitutions.insert(param.clone(), arg.clone());
        }
        for member in &ty.members {
            let member = member.substituted(&substitutions);
            let duplicate = if keep_overloads {
                out.iter().any(|existing| {
                    existing.name == member.name
                        && existing.kind == member.kind
                        && existing.detail == member.detail
                })
            } else {
                out.iter()
                    .any(|existing| existing.name == member.name && existing.kind == member.kind)
            };
            if !duplicate {
                out.push(member);
            }
        }
        for supertype in &ty.supertypes_full {
            let resolved = substitute_type(supertype, &substitutions);
            self.collect_generic_members(&resolved, visited, out, keep_overloads);
        }
    }

    fn collect_all_members(
        &self,
        type_name: &str,
        visited: &mut Vec<String>,
        out: &mut Vec<MemberType>,
    ) {
        let simple = type_name.rsplit('.').next().unwrap_or(type_name);
        if visited.iter().any(|name| name == simple) {
            return;
        }
        visited.push(simple.to_owned());
        let Some(ty) = self.find_type(simple) else {
            return;
        };
        for member in &ty.members {
            if !out.iter().any(|existing| {
                existing.name == member.name
                    && existing.kind == member.kind
                    && existing.detail == member.detail
            }) {
                out.push(member.clone());
            }
        }
        for supertype in &ty.supertypes {
            self.collect_all_members(supertype, visited, out);
        }
    }

    fn collect_members(
        &self,
        type_name: &str,
        visited: &mut Vec<String>,
        out: &mut Vec<MemberType>,
    ) {
        let simple = type_name.rsplit('.').next().unwrap_or(type_name);
        if visited.iter().any(|name| name == simple) {
            return;
        }
        visited.push(simple.to_owned());
        let Some(ty) = self.find_type(simple) else {
            return;
        };
        for member in &ty.members {
            if !out
                .iter()
                .any(|existing| existing.name == member.name && existing.kind == member.kind)
            {
                out.push(member.clone());
            }
        }
        for supertype in &ty.supertypes {
            self.collect_members(supertype, visited, out);
        }
    }
}

pub fn builtins() -> &'static BuiltinIndex {
    static INDEX: OnceLock<BuiltinIndex> = OnceLock::new();
    INDEX.get_or_init(BuiltinIndex::load)
}

fn ensure_archive_loaded(state: &mut ExternalState, path: &Path) {
    if state.archives.contains_key(path) || state.failed_archives.contains(path) {
        return;
    }
    match Archive::open(path) {
        Some(archive) => {
            state.archives.insert(path.to_path_buf(), archive);
        }
        None => {
            state.failed_archives.insert(path.to_path_buf());
        }
    }
}

fn ensure_jimage_loaded(state: &mut ExternalState) {
    if state.jimage.is_some() || state.failed_jimage {
        return;
    }
    let Some(path) = state.modules_image.clone() else {
        return;
    };
    match JImage::open(&path) {
        Some(image) => state.jimage = Some(image),
        None => state.failed_jimage = true,
    }
}

fn list_jmods(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| {
            path.extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("jmod"))
        })
        .collect();
    paths.sort();
    // java.base contains the most frequently referenced packages.
    if let Some(position) = paths
        .iter()
        .position(|path| path.file_name().and_then(|name| name.to_str()) == Some("java.base.jmod"))
    {
        let base = paths.remove(position);
        paths.insert(0, base);
    }
    paths
}

fn ensure_jmod_paths(state: &mut ExternalState) {
    if state.jmod_paths.is_none() {
        state.jmod_paths = state.jmods_dir.as_ref().map(|dir| list_jmods(dir));
    }
}

/// All archive containers (regular jars, JDK 8 rt.jar, JDK 9+ jmods) in the
/// order they are searched. The jimage is handled separately as a lazy image.
fn external_archive_paths(state: &mut ExternalState) -> Vec<PathBuf> {
    ensure_jmod_paths(state);
    let jmod_count = state.jmod_paths.as_ref().map_or(0, Vec::len);
    let mut paths = Vec::with_capacity(state.jars.len() + state.rt_jars.len() + jmod_count);
    paths.extend(state.jars.iter().cloned());
    paths.extend(state.rt_jars.iter().cloned());
    if let Some(jmod_paths) = &state.jmod_paths {
        paths.extend(jmod_paths.iter().cloned());
    }
    paths
}

fn jdk_module_names(state: &mut ExternalState, prefix: &str) -> Vec<String> {
    let mut names = Vec::new();
    if let Some(dir) = &state.jmods_dir
        && let Ok(entries) = fs::read_dir(dir)
    {
        for entry in entries.flatten() {
            let path = entry.path();
            if path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("jmod"))
                && let Some(stem) = path.file_stem().and_then(|stem| stem.to_str())
            {
                names.push(stem.to_owned());
            }
        }
    }
    if state.modules_image.is_some() {
        ensure_jimage_loaded(state);
        if let Some(image) = state.jimage.as_ref() {
            names.extend(image.module_names().map(str::to_owned));
        }
    }
    names.retain(|name| name.starts_with(prefix));
    names.sort();
    names.dedup();
    names
}

fn jdk_module_origin(state: &mut ExternalState, name: &str) -> Option<PathBuf> {
    if let Some(dir) = &state.jmods_dir {
        let path = dir.join(format!("{name}.jmod"));
        if path.is_file() {
            return Some(path);
        }
    }
    if state.modules_image.is_some() {
        ensure_jimage_loaded(state);
        if state
            .jimage
            .as_ref()
            .is_some_and(|image| image.has_module(name))
        {
            return state.modules_image.clone();
        }
    }
    None
}

fn fqn_class_candidates(fqn: &str) -> Vec<String> {
    let standard = format!("{}.class", fqn.replace('.', "/"));
    let mut candidates = vec![standard.clone()];
    let parts: Vec<&str> = fqn.split('.').collect();
    if let Some(first_upper) = parts.iter().position(|part| {
        part.chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_uppercase())
    }) && first_upper > 0
        && first_upper + 1 < parts.len()
    {
        let package_path = parts[..first_upper].join("/");
        let type_path = parts[first_upper..].join("$");
        let nested = format!("{package_path}/{type_path}.class");
        if nested != standard {
            candidates.push(nested);
        }
    }
    candidates
}

fn ensure_package_archives(state: &mut ExternalState) {
    if state.package_archives.is_some() {
        return;
    }
    let mut index: HashMap<String, Vec<PathBuf>> = HashMap::new();
    for archive_path in external_archive_paths(state) {
        ensure_archive_loaded(state, &archive_path);
        if let Some(archive) = state.archives.get(&archive_path) {
            for entry in archive.sorted_class_names() {
                if let Some((package, _)) = entry.rsplit_once('/') {
                    let list = index.entry(package.to_owned()).or_default();
                    if list.last() != Some(&archive_path) {
                        list.push(archive_path.clone());
                    }
                }
            }
        }
    }
    state.package_archives = Some(index);
}

fn find_location_locked(state: &mut ExternalState, candidates: &[String]) -> Option<ClassLocation> {
    if !state.class_dirs.is_empty() {
        let class_dirs = state.class_dirs.clone();
        for dir in class_dirs {
            for candidate in candidates {
                let path = dir.join(candidate);
                if path.is_file() {
                    return Some(ClassLocation::File(path));
                }
            }
        }
    }
    ensure_package_archives(state);
    let packages: Vec<String> = candidates
        .iter()
        .filter_map(|candidate| {
            candidate
                .rsplit_once('/')
                .map(|(package, _)| package.to_owned())
        })
        .collect();
    for package in packages {
        let Some(archives) = state
            .package_archives
            .as_ref()
            .and_then(|index| index.get(&package))
            .cloned()
        else {
            continue;
        };
        for archive_path in archives {
            if let Some(archive) = state.archives.get(&archive_path) {
                for candidate in candidates {
                    if let Some(entry) = archive.resolve_class_entry(candidate) {
                        return Some(ClassLocation::Archive {
                            archive: archive_path.clone(),
                            entry,
                        });
                    }
                }
            }
        }
    }
    if state.modules_image.is_some() {
        ensure_jimage_loaded(state);
        if let Some(jimage) = state.jimage.as_ref() {
            for candidate in candidates {
                if jimage.has_class(candidate) {
                    return Some(ClassLocation::JImage {
                        entry: candidate.clone(),
                    });
                }
            }
        }
    }
    None
}

fn load_type_from_location(
    state: &mut ExternalState,
    location: &ClassLocation,
) -> Option<Arc<BuiltinType>> {
    let bytes = match location {
        ClassLocation::Archive { archive, entry } => {
            state.archives.get(archive)?.read_class(entry)?
        }
        ClassLocation::JImage { entry } => state.jimage.as_ref()?.read_class(entry)?,
        ClassLocation::File(path) => fs::read(path).ok()?,
    };
    let nested = match location {
        ClassLocation::Archive { entry, .. } => {
            entry.rsplit('/').next().unwrap_or(entry).contains('$')
        }
        ClassLocation::JImage { entry } => entry.rsplit('/').next().unwrap_or(entry).contains('$'),
        ClassLocation::File(path) => path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.contains('$')),
    };
    let ty = Arc::new(parse_class(&bytes)?);
    if !nested {
        let fqn = if ty.package.is_empty() {
            ty.name.clone()
        } else {
            format!("{}.{}", ty.package, ty.name)
        };
        state.cache.insert(fqn, ty.clone());
    }
    Some(ty)
}

fn load_fqn_locked(state: &mut ExternalState, fqn: &str) -> Option<Arc<BuiltinType>> {
    if state.is_empty() {
        return None;
    }
    if let Some(found) = state.cache.get(fqn) {
        return Some(found.clone());
    }
    let candidates = fqn_class_candidates(fqn);
    let location = find_location_locked(state, &candidates)?;
    let ty = load_type_from_location(state, &location)?;
    state.cache.insert(fqn.to_owned(), ty.clone());
    Some(ty)
}

fn scan_class_dir(
    base: &Path,
    dir: &Path,
    depth: usize,
    index: &mut HashMap<String, ClassLocation>,
) {
    if depth > 16 {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            scan_class_dir(base, &path, depth + 1, index);
        } else if path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext == "class")
        {
            let Ok(relative) = path.strip_prefix(base) else {
                continue;
            };
            let key: String = relative
                .components()
                .map(|component| component.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            insert_class_index(index, &key, ClassLocation::File(path));
        }
    }
}

fn insert_class_index(
    index: &mut HashMap<String, ClassLocation>,
    entry: &str,
    location: ClassLocation,
) {
    let Some(stem) = entry.strip_suffix(".class") else {
        return;
    };
    if entry.starts_with("META-INF/") {
        return;
    }
    let file = stem.rsplit('/').next().unwrap_or(stem);
    if file == "module-info" || file == "package-info" {
        return;
    }
    // Nested classes are not indexed by simple name: many types share a
    // nested name such as `Builder`, and Java refers to them through their
    // outer type or an explicit import.
    if file.contains('$') {
        return;
    }
    let simple = file;
    if simple.is_empty()
        || !simple
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_alphabetic() || ch == '_')
    {
        return;
    }
    index.entry(simple.to_owned()).or_insert(location);
}

fn build_simple_index_locked(state: &mut ExternalState) {
    if state.simple_index.is_some() {
        return;
    }
    let mut index: HashMap<String, ClassLocation> = HashMap::new();
    for dir in state.class_dirs.clone() {
        scan_class_dir(&dir, &dir, 0, &mut index);
    }
    for archive_path in external_archive_paths(state) {
        ensure_archive_loaded(state, &archive_path);
        if let Some(archive) = state.archives.get(&archive_path) {
            for entry in archive.sorted_class_names() {
                insert_class_index(
                    &mut index,
                    entry,
                    ClassLocation::Archive {
                        archive: archive_path.clone(),
                        entry: entry.to_owned(),
                    },
                );
            }
        }
    }
    if state.modules_image.is_some() {
        ensure_jimage_loaded(state);
        if let Some(jimage) = state.jimage.as_ref() {
            for entry in jimage.sorted_class_names() {
                insert_class_index(
                    &mut index,
                    entry,
                    ClassLocation::JImage {
                        entry: entry.to_owned(),
                    },
                );
            }
        }
    }
    // Prefer classes whose package matches a well-known java.* prefix when
    // more than one archive exposes the same simple name.
    state.simple_index = Some(index);
}

fn find_simple_locked(state: &mut ExternalState, simple: &str) -> Option<Arc<BuiltinType>> {
    if state.is_empty() {
        return None;
    }
    build_simple_index_locked(state);
    let location = state.simple_index.as_ref()?.get(simple).cloned()?;
    let ty = load_type_from_location(state, &location)?;
    state.simple_cache.insert(simple.to_owned(), ty.clone());
    Some(ty)
}

/// JDK module names available from the configured JDK (jmods directory or
/// the jimage of `lib/modules`). Empty for JDK 8 and when no JDK is found.
pub fn module_names(prefix: &str) -> Vec<String> {
    let index = builtins();
    let mut state = index.external.write().unwrap_or_else(|e| e.into_inner());
    if state.is_empty() {
        return Vec::new();
    }
    jdk_module_names(&mut state, prefix)
}

/// The archive/container holding a JDK module: its jmod file when the JDK has
/// `jmods`, the `lib/modules` image otherwise. None for JDK 8 or no JDK.
pub fn module_origin(name: &str) -> Option<PathBuf> {
    let index = builtins();
    let mut state = index.external.write().unwrap_or_else(|e| e.into_inner());
    if state.is_empty() {
        return None;
    }
    jdk_module_origin(&mut state, name)
}

pub fn generic_type_names() -> Vec<String> {
    builtins().generic_type_names()
}

/// Collects external class FQNs matching `prefix` for import completion.
pub fn external_import_candidates(prefix: &str, limit: usize) -> Vec<(String, SymbolKind)> {
    let index = builtins();
    let mut state = index.external.write().unwrap_or_else(|e| e.into_inner());
    if state.is_empty() || limit == 0 {
        return Vec::new();
    }
    let mut seen = HashSet::new();
    let mut result = Vec::new();
    for archive_path in external_archive_paths(&mut state) {
        ensure_archive_loaded(&mut state, &archive_path);
        if let Some(archive) = state.archives.get(&archive_path) {
            for entry in archive.sorted_class_names() {
                if push_external_type(&mut result, &mut seen, entry, prefix, limit) {
                    break;
                }
            }
        }
        if result.len() >= limit {
            break;
        }
    }
    if result.len() < limit && state.modules_image.is_some() {
        ensure_jimage_loaded(&mut state);
        if let Some(jimage) = state.jimage.as_ref() {
            for entry in jimage.sorted_class_names() {
                if push_external_type(&mut result, &mut seen, entry, prefix, limit) {
                    break;
                }
            }
        }
    }
    result
}

fn push_external_type(
    result: &mut Vec<(String, SymbolKind)>,
    seen: &mut HashSet<String>,
    entry: &str,
    prefix: &str,
    limit: usize,
) -> bool {
    if let Some(fqn) = class_entry_to_fqn(entry)
        && fqn.starts_with(prefix)
        && seen.insert(fqn.clone())
    {
        result.push((fqn, SymbolKind::Class));
    }
    result.len() >= limit
}

fn class_entry_to_fqn(entry: &str) -> Option<String> {
    let stem = entry.strip_suffix(".class")?;
    let file = stem.rsplit('/').next().unwrap_or(stem);
    if file == "module-info" || file == "package-info" || file.contains('$') {
        // Skip nested/anonymous classes in import completion to keep entries
        // unambiguous with top-level class names.
        return None;
    }
    Some(stem.replace('/', "."))
}

/// External classes whose simple name contains `query` (case-insensitive), for
/// `workspace/symbol`. Only called for queries that look like a type name.
pub fn search_external_symbols(query: &str, limit: usize) -> Vec<(String, SymbolKind)> {
    let index = builtins();
    let needle = query.to_lowercase();
    let mut result = Vec::new();
    let mut seen = HashSet::new();
    for ty in &index.types {
        if ty.name.to_lowercase().contains(&needle)
            && seen.insert(ty.package.clone() + "." + &ty.name)
        {
            let fqn = if ty.package.is_empty() {
                ty.name.clone()
            } else {
                format!("{}.{}", ty.package, ty.name)
            };
            result.push((fqn, ty.kind));
            if result.len() >= limit {
                return result;
            }
        }
    }
    let mut state = index.external.write().unwrap_or_else(|e| e.into_inner());
    if state.is_empty() {
        return result;
    }
    build_simple_index_locked(&mut state);
    let locations: Vec<(String, ClassLocation)> = state
        .simple_index
        .as_ref()
        .into_iter()
        .flat_map(|entries| entries.iter())
        .filter(|(simple, _)| simple.to_lowercase().contains(&needle))
        .take(limit.saturating_sub(result.len()))
        .map(|(simple, location)| (simple.clone(), location.clone()))
        .collect();
    for (simple, location) in locations {
        if let Some(ty) = load_type_from_location(&mut state, &location) {
            let fqn = if ty.package.is_empty() {
                ty.name.clone()
            } else {
                format!("{}.{}", ty.package, ty.name)
            };
            if seen.insert(fqn.clone()) {
                result.push((fqn, ty.kind));
            }
        } else if seen.insert(simple.clone()) {
            result.push((simple, SymbolKind::Class));
        }
        if result.len() >= limit {
            break;
        }
    }
    result
}

/// Physical archive/container kind holding an external class.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExternalKind {
    Jar,
    Jmod,
    JImage,
}

#[derive(Clone, Debug)]
pub struct ExternalOrigin {
    pub archive: PathBuf,
    pub entry: String,
    pub kind: ExternalKind,
    pub module: Option<String>,
}

/// Entry names to try in a source archive for a class source file.
pub fn source_candidates(module: Option<&str>, relative: &str) -> Vec<String> {
    let mut candidates = Vec::new();
    if let Some(module) = module.filter(|module| !module.is_empty()) {
        candidates.push(format!("{module}/{relative}"));
    }
    candidates.push(relative.to_owned());
    candidates
}

impl ExternalOrigin {
    /// The source path relative to a source archive, e.g. `java/lang/String.java`.
    pub fn source_relative(&self) -> Option<String> {
        let class_stem = self.entry.strip_suffix(".class")?;
        let outer = class_stem.split('$').next()?;
        Some(format!("{outer}.java"))
    }

    /// The JDK `src.zip` or sibling `-sources.jar` for this external class.
    pub fn source_archive(&self) -> Option<(PathBuf, Option<String>)> {
        match self.kind {
            ExternalKind::Jar => {
                let file_name = self.archive.file_name()?.to_str()?;
                let stem = file_name.strip_suffix(".jar")?;
                let candidate = self.archive.with_file_name(format!("{stem}-sources.jar"));
                candidate.is_file().then_some((candidate, None))
            }
            ExternalKind::Jmod => {
                let jdk = self.archive.parent()?.parent()?;
                let candidate = jdk.join("lib").join("src.zip");
                candidate
                    .is_file()
                    .then(|| (candidate, self.module.clone()))
            }
            ExternalKind::JImage => {
                let lib = self.archive.parent()?;
                let candidate = lib.join("src.zip");
                candidate
                    .is_file()
                    .then(|| (candidate, self.module.clone()))
            }
        }
    }

    /// The source archive and the candidate entry paths inside it.
    pub fn source_location(&self) -> Option<(PathBuf, Vec<String>)> {
        let (archive, module) = self.source_archive()?;
        let relative = self.source_relative()?;
        Some((archive, source_candidates(module.as_deref(), &relative)))
    }

    /// Reads this class file from its jar, jmod or jimage container.
    pub fn class_bytes(&self) -> Option<Vec<u8>> {
        match self.kind {
            ExternalKind::JImage => {
                let image = JImage::open(&self.archive)?;
                let entry = self.entry.trim_start_matches('/');
                image
                    .read_class(entry)
                    .or_else(|| image.read_class(&format!("/{entry}")))
            }
            ExternalKind::Jar | ExternalKind::Jmod => {
                let archive = Archive::open_all(&self.archive)?;
                let entry = self.entry.trim_start_matches('/').to_owned();
                let stripped = entry.strip_prefix("classes/").unwrap_or(&entry).to_owned();
                for candidate in [
                    entry.clone(),
                    format!("classes/{stripped}"),
                    stripped.clone(),
                ] {
                    if let Some(bytes) = archive.read_entry(&candidate) {
                        return Some(bytes);
                    }
                }
                archive.read_class(&stripped)
            }
        }
    }
}

/// Returns the archive/container and entry holding an external class, if it is
/// available from the configured classpath/JDK.
pub fn external_class_origin(fqn: &str) -> Option<ExternalOrigin> {
    let index = builtins();
    let mut state = index.external.write().unwrap_or_else(|e| e.into_inner());
    if state.is_empty() {
        return None;
    }
    let candidates = fqn_class_candidates(fqn);
    let location = find_location_locked(&mut state, &candidates)?;
    match location {
        ClassLocation::Archive { archive, entry } => {
            let is_jmod = archive
                .extension()
                .and_then(|extension| extension.to_str())
                .is_some_and(|extension| extension.eq_ignore_ascii_case("jmod"));
            let (kind, module) = if is_jmod {
                (
                    ExternalKind::Jmod,
                    archive
                        .file_stem()
                        .and_then(|name| name.to_str())
                        .map(str::to_owned),
                )
            } else {
                (ExternalKind::Jar, None)
            };
            Some(ExternalOrigin {
                archive,
                entry,
                kind,
                module,
            })
        }
        ClassLocation::JImage { entry } => {
            let module = state
                .jimage
                .as_ref()
                .and_then(|image| image.class_module(&entry))
                .filter(|module| !module.is_empty())
                .map(str::to_owned);
            Some(ExternalOrigin {
                archive: state.modules_image.clone()?,
                entry,
                kind: ExternalKind::JImage,
                module,
            })
        }
        ClassLocation::File(_) => None,
    }
}

/// Returns the archive/module file that contains `fqn`, when available from
/// the configured external classpath or JDK (used for external navigation links).
pub fn type_archive_path(fqn: &str) -> Option<PathBuf> {
    let index = builtins();
    let mut state = index.external.write().unwrap_or_else(|e| e.into_inner());
    if state.is_empty() {
        return None;
    }
    let candidates = fqn_class_candidates(fqn);
    let location = find_location_locked(&mut state, &candidates)?;
    match location {
        ClassLocation::Archive { archive, .. } => Some(archive),
        ClassLocation::File(path) => Some(path),
        ClassLocation::JImage { .. } => state.modules_image.clone(),
    }
}

/// Configures the embedded JDK index with project classpath/jars and JDK
/// jmods/rt.jar so unknown types can be loaded on demand from class files.
pub fn invalidate_external_names(names: &std::collections::HashSet<String>) {
    if names.is_empty() {
        return;
    }
    {
        let mut state = builtins()
            .external
            .write()
            .unwrap_or_else(|e| e.into_inner());
        let simple =
            |fqn: &str| -> String { fqn.rsplit(['.', '$']).next().unwrap_or(fqn).to_owned() };
        state.cache.retain(|fqn, _| !names.contains(&simple(fqn)));
        state.simple_cache.retain(|name, _| !names.contains(name));
        state
            .missing_fqns
            .retain(|fqn| !names.contains(&simple(fqn)));
        state.missing_simple.retain(|name| !names.contains(name));
    }
}

pub fn configure_external(config: &ProjectConfig) {
    let index = builtins();
    {
        let mut state = index.external.write().unwrap_or_else(|e| e.into_inner());
        state.jars = config.jars.clone();
        state.class_dirs = config.class_dirs.clone();
        state.jmods_dir = config.jmods_dir.clone();
        state.jmod_paths = None;
        state.rt_jars = config.rt_jars.clone();
        state.modules_image = config.modules_image.clone();
        state.archives.clear();
        state.failed_archives.clear();
        state.jimage = None;
        state.failed_jimage = false;
        state.cache.clear();
        state.simple_cache.clear();
        state.missing_fqns.clear();
        state.missing_simple.clear();
        state.simple_index = None;
        state.package_archives = None;
    }
    crate::sourceparams::clear();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_common_jdk_types() {
        let index = builtins();
        let string = index.find_type("String").expect("String");
        assert_eq!(string.package, "java.lang");
        assert!(string.members.iter().any(|member| member.name == "length"));
        assert_eq!(
            index.field_type("System", "out").as_deref(),
            Some("PrintStream")
        );
        let list_members = index.members_with_inherited("ArrayList");
        assert!(list_members.iter().any(|member| member.name == "add"));
        assert!(list_members.iter().any(|member| member.name == "iterator"));
        assert!(list_members.iter().any(|member| member.name == "size"));
        let stream_members = index.members_with_inherited("PrintStream");
        assert!(stream_members.iter().any(|member| member.name == "println"));
        assert!(index.find_fqn("java.util.List").is_some());
        assert!(index.find_fqn("java.lang.StringBuilder").is_some());
        assert!(
            index
                .members_with_inherited("Math")
                .iter()
                .any(|member| member.name == "max")
        );
        assert!(index.find_fqn("java.lang.Math").is_some());
    }

    #[test]
    fn lists_modules_from_jimage_and_handles_legacy_or_missing_jdk() {
        let path = std::env::temp_dir().join(format!(
            "arro-jls-builtins-modules-{}.jimage",
            std::process::id()
        ));
        let bytes = crate::jimage::test_support::build_test_image(&[
            ("java.base", "java/lang/Object.class", b"ABCD"),
            ("java.se", "module-info.class", b"ABCD"),
            ("java.sql", "java/sql/Connection.class", b"ABCD"),
        ]);
        fs::write(&path, bytes).unwrap();

        let mut image = ExternalState {
            modules_image: Some(path.clone()),
            ..Default::default()
        };
        assert_eq!(
            jdk_module_names(&mut image, "java."),
            vec!["java.base", "java.se", "java.sql"]
        );
        assert_eq!(
            jdk_module_names(&mut image, "java.s"),
            vec!["java.se", "java.sql"]
        );
        assert_eq!(
            jdk_module_origin(&mut image, "java.sql"),
            Some(path.clone())
        );
        assert_eq!(jdk_module_origin(&mut image, "jdk.compiler"), None);

        let mut legacy = ExternalState {
            rt_jars: vec![PathBuf::from("rt.jar")],
            ..Default::default()
        };
        assert!(jdk_module_names(&mut legacy, "").is_empty());
        assert_eq!(jdk_module_origin(&mut legacy, "java.base"), None);

        let mut empty = ExternalState::default();
        assert!(jdk_module_names(&mut empty, "").is_empty());
        assert_eq!(jdk_module_origin(&mut empty, "java.base"), None);

        let _ = fs::remove_file(path);
    }

    #[test]
    fn external_origin_finds_sources_for_jimage_and_jmod() {
        let root =
            std::env::temp_dir().join(format!("arro-jls-builtins-sources-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let lib = root.join("lib");
        let jmods = root.join("jmods");
        fs::create_dir_all(&lib).unwrap();
        fs::create_dir_all(&jmods).unwrap();
        let modules = lib.join("modules");
        let src_zip = lib.join("src.zip");
        let jmod = jmods.join("java.base.jmod");
        fs::write(&modules, b"modules").unwrap();
        fs::write(&src_zip, b"zip").unwrap();
        fs::write(&jmod, b"jmod").unwrap();

        let jimage = ExternalOrigin {
            archive: modules.clone(),
            entry: "java/lang/String.class".to_owned(),
            kind: ExternalKind::JImage,
            module: Some("java.base".to_owned()),
        };
        assert_eq!(
            jimage.source_archive(),
            Some((src_zip.clone(), Some("java.base".to_owned())))
        );
        assert_eq!(
            jimage.source_location(),
            Some((
                src_zip.clone(),
                vec![
                    "java.base/java/lang/String.java".to_owned(),
                    "java/lang/String.java".to_owned()
                ]
            ))
        );

        let jmod = ExternalOrigin {
            archive: jmod,
            entry: "java/lang/String.class".to_owned(),
            kind: ExternalKind::Jmod,
            module: Some("java.base".to_owned()),
        };
        assert_eq!(jmod.source_archive(), jimage.source_archive());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn loads_external_jdk_class_when_configured() {
        let Some(jdk) = std::env::var_os("ARRO_JLS_TEST_JDK") else {
            return;
        };
        let config = ProjectConfig {
            jmods_dir: Some(PathBuf::from(jdk).join("jmods")),
            ..Default::default()
        };
        configure_external(&config);
        let index = builtins();
        let local_date = index.find_fqn("java.time.LocalDate").expect("LocalDate");
        assert_eq!(local_date.package, "java.time");
        assert!(local_date.kind == SymbolKind::Class);
        let members = index.members_with_inherited_for("LocalDate");
        assert!(
            members.iter().any(|member| member.name == "now"),
            "{:?}",
            members.iter().map(|m| &m.name).collect::<Vec<_>>()
        );
        assert!(members.iter().any(|member| member.name == "getYear"));
        let list = index.find_fqn("java.util.List").expect("List");
        assert!(!list.members.is_empty());
        configure_external(&ProjectConfig::default());
    }

    #[test]
    fn simple_name_cache_does_not_leak_into_fqn_lookup() {
        let index = builtins();
        let fake = Arc::new(BuiltinType {
            name: "ISO_8859_1".to_owned(),
            package: "sun.nio.cs".to_owned(),
            kind: SymbolKind::Class,
            detail: "class ISO_8859_1".to_owned(),
            supertypes: Vec::new(),
            supertypes_full: Vec::new(),
            supertypes_qualified: Vec::new(),
            type_params: Vec::new(),
            type_param_bounds: Vec::new(),
            type_param_bounds_qualified: Vec::new(),
            members: Vec::new(),
            is_final: false,
            is_abstract: false,
            is_sealed: false,
            is_non_sealed: false,
            permits: Vec::new(),
        });
        {
            let mut state = index.external.write().unwrap_or_else(|e| e.into_inner());
            state.simple_cache.insert("ISO_8859_1".to_owned(), fake);
        }
        assert!(index.find_external_fqn("ISO_8859_1").is_none());
        {
            let mut state = index.external.write().unwrap_or_else(|e| e.into_inner());
            state.simple_cache.remove("ISO_8859_1");
        }
    }

    #[test]
    fn loads_jimage_modules_when_configured() {
        let Some(jdk) = std::env::var_os("ARRO_JLS_TEST_JDK") else {
            return;
        };
        let modules = PathBuf::from(jdk).join("lib").join("modules");
        if !modules.is_file() {
            return;
        }
        let config = ProjectConfig {
            modules_image: Some(modules),
            ..Default::default()
        };
        configure_external(&config);
        let index = builtins();
        let concurrent = index
            .find_fqn("java.util.concurrent.ConcurrentHashMap")
            .expect("ConcurrentHashMap");
        assert_eq!(concurrent.package, "java.util.concurrent");
        let members = index.members_with_inherited_for("ConcurrentHashMap");
        assert!(
            members
                .iter()
                .any(|member| member.name == "computeIfAbsent"),
            "{:?}",
            members.iter().map(|m| &m.name).collect::<Vec<_>>()
        );
        configure_external(&ProjectConfig::default());
    }

    #[test]
    fn poisoned_external_cache_lock_recovers() {
        let index = builtins();
        let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = index.external.write().unwrap();
            panic!("poison the external cache lock");
        }));
        assert!(poisoned.is_err());
        assert!(index.external.read().is_err());
        assert!(index.external.write().is_err());
        let _ = index.package_exists("java.lang");
        let _ = crate::builtins::generic_type_names();
        let mut state = index.external.write().unwrap_or_else(|e| e.into_inner());
        state.simple_cache.clear();
    }
}
