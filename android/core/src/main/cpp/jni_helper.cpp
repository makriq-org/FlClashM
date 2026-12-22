#include "jni_helper.h"

#include <cstdlib>
#include <malloc.h>
#include <cstring>
#include <pthread.h>

static JavaVM *global_vm;

static jclass c_string;
static jmethodID m_new_string;
static jmethodID m_get_bytes;

static pthread_once_t jni_key_once = PTHREAD_ONCE_INIT;
static pthread_key_t jni_thread_key;
static bool jni_key_ready = false;

static void jni_thread_destructor(void *value) {
    if (value == nullptr) return;
    JavaVM *vm = global_vm;
    if (vm != nullptr) {
        vm->DetachCurrentThread();
    }
}

static void init_jni_thread_key() {
    jni_key_ready = (pthread_key_create(&jni_thread_key, jni_thread_destructor) == 0);
}

void initialize_jni(JavaVM *vm, JNIEnv *env) {
    global_vm = vm;
    pthread_once(&jni_key_once, init_jni_thread_key);

    c_string = reinterpret_cast<jclass>(new_global(find_class("java/lang/String")));
    m_new_string = find_method(c_string, "<init>", "([B)V");
    m_get_bytes = find_method(c_string, "getBytes", "()[B");
}

JavaVM *global_java_vm() {
    return global_vm;
}

static char *empty_c_string() {
    const auto s = static_cast<char *>(malloc(1));
    s[0] = 0;
    return s;
}

char *jni_get_string(JNIEnv *env, jstring str) {
    if (str == nullptr) return empty_c_string();
    const auto array = reinterpret_cast<jbyteArray>(env->CallObjectMethod(str, m_get_bytes));
    if (env->ExceptionCheck() || array == nullptr) {
        env->ExceptionClear();
        if (array) env->DeleteLocalRef(array);
        return empty_c_string();
    }
    const int length = env->GetArrayLength(array);
    const auto content = static_cast<char *>(malloc(length + 1));
    env->GetByteArrayRegion(array, 0, length, reinterpret_cast<jbyte *>(content));
    content[length] = 0;
    env->DeleteLocalRef(array);
    return content;
}

jstring jni_new_string(JNIEnv *env, const char *str) {
    const auto length = static_cast<int>(strlen(str));
    const auto array = env->NewByteArray(length);
    env->SetByteArrayRegion(array, 0, length, reinterpret_cast<const jbyte *>(str));
    const auto result = reinterpret_cast<jstring>(env->NewObject(c_string, m_new_string, array));
    env->DeleteLocalRef(array);
    return result;
}

int jni_catch_exception(JNIEnv *env) {
    const int result = env->ExceptionCheck();
    if (result) {
        env->ExceptionDescribe();
        env->ExceptionClear();
    }
    return result;
}

void jni_attach_thread(scoped_jni *jni) {
    JavaVM *vm = global_java_vm();
    if (vm == nullptr) {
        jni->env = nullptr;
        jni->require_release = 0;
        return;
    }
    pthread_once(&jni_key_once, init_jni_thread_key);
    if (jni_key_ready) {
        if (auto *cached = static_cast<JNIEnv *>(pthread_getspecific(jni_thread_key));
            cached != nullptr) {
            jni->env = cached;
            jni->require_release = 0;
            return;
        }
    }
    if (vm->GetEnv(reinterpret_cast<void **>(&jni->env), JNI_VERSION_1_6) == JNI_OK) {
        jni->require_release = 0;
        return;
    }
    if (jni_key_ready) {
        if (vm->AttachCurrentThreadAsDaemon(&jni->env, nullptr) != JNI_OK) {
            jni->env = nullptr;
            jni->require_release = 0;
            return;
        }
        pthread_setspecific(jni_thread_key, jni->env);
        jni->require_release = 0;
        return;
    }
    if (vm->AttachCurrentThread(&jni->env, nullptr) != JNI_OK) {
        jni->env = nullptr;
        jni->require_release = 0;
        return;
    }
    jni->require_release = 1;
}

void jni_detach_thread(const scoped_jni *env) {
    JavaVM *vm = global_java_vm();
    if (env->require_release) {
        vm->DetachCurrentThread();
    }
}

void release_string(char **str) {
    free(*str);
}