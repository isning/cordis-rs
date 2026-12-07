#include "plugin.h"
#include <stdlib.h>

struct exports_cordis_plugin_guest_plugin_plugin_instance_t {
  uint32_t marker;
  cordis_plugin_context_own_context_t context;
};

static struct exports_cordis_plugin_guest_plugin_plugin_instance_t instance = { 42, { 0 } };

void exports_cordis_plugin_guest_plugin_descriptor(
    exports_cordis_plugin_guest_plugin_plugin_descriptor_t *ret) {
  plugin_string_dup(&ret->id, "cordis.fixture.c");
  plugin_string_dup(&ret->world_coordinate, "cordis:plugin/plugin@0.1.0");
  plugin_string_dup(&ret->value_schema, "cordis:value-packet@0.1.0");
  ret->services.ptr = NULL;
  ret->services.len = 0;
  ret->events.ptr = NULL;
  ret->events.len = 0;
  ret->effect_contracts.ptr = malloc(2 * sizeof(cordis_plugin_types_contract_id_t));
  ret->effect_contracts.len = 2;
  ret->effect_contracts.ptr[0] = 7;
  ret->effect_contracts.ptr[1] = 8;
}

bool exports_cordis_plugin_guest_plugin_method_plugin_instance_invoke(
    exports_cordis_plugin_guest_plugin_borrow_plugin_instance_t self,
    exports_cordis_plugin_guest_plugin_callback_id_t callback,
    exports_cordis_plugin_guest_plugin_value_packet_t *call,
    exports_cordis_plugin_guest_plugin_value_packet_t *ret,
    exports_cordis_plugin_guest_plugin_guest_error_t *err) {
  (void) self;
  (void) callback;
  (void) call;
  (void) err;
  ret->root = 0;
  ret->nodes.ptr = malloc(sizeof(cordis_plugin_types_value_node_t));
  ret->nodes.len = 1;
  ret->nodes.ptr[0].tag = CORDIS_PLUGIN_TYPES_VALUE_NODE_UNIT;
  ret->resources.ptr = NULL;
  ret->resources.len = 0;
  return true;
}

bool exports_cordis_plugin_guest_plugin_method_plugin_instance_invoke_capability(
    exports_cordis_plugin_guest_plugin_borrow_plugin_instance_t self,
    exports_cordis_plugin_guest_plugin_callback_id_t callback,
    exports_cordis_plugin_guest_plugin_value_packet_t *call,
    exports_cordis_plugin_guest_plugin_list_own_capability_owner_t *owners,
    exports_cordis_plugin_guest_plugin_list_own_capability_reference_t *borrows,
    exports_cordis_plugin_guest_plugin_list_own_capability_stream_sender_t *senders,
    exports_cordis_plugin_guest_plugin_list_own_capability_stream_receiver_t *receivers,
    exports_cordis_plugin_guest_plugin_value_packet_t *ret,
    exports_cordis_plugin_guest_plugin_guest_error_t *err) {
  for (size_t i = 0; i < owners->len; ++i) {
    cordis_plugin_portable_capability_capability_owner_drop_own(owners->ptr[i]);
  }
  for (size_t i = 0; i < borrows->len; ++i) {
    cordis_plugin_portable_capability_capability_reference_drop_own(borrows->ptr[i]);
  }
  for (size_t i = 0; i < senders->len; ++i) {
    cordis_plugin_portable_capability_capability_stream_sender_drop_own(senders->ptr[i]);
  }
  for (size_t i = 0; i < receivers->len; ++i) {
    cordis_plugin_portable_capability_capability_stream_receiver_drop_own(receivers->ptr[i]);
  }
  return exports_cordis_plugin_guest_plugin_method_plugin_instance_invoke(
      self, callback, call, ret, err);
}

bool exports_cordis_plugin_guest_plugin_method_plugin_instance_invoke_around(
    exports_cordis_plugin_guest_plugin_borrow_plugin_instance_t self,
    exports_cordis_plugin_guest_plugin_callback_id_t callback,
    exports_cordis_plugin_guest_plugin_value_packet_t *call,
    exports_cordis_plugin_guest_plugin_own_continuation_t next,
    exports_cordis_plugin_guest_plugin_value_packet_t *ret,
    exports_cordis_plugin_guest_plugin_around_error_t *err) {
  (void) err;
  cordis_plugin_portable_event_continuation_drop_own(next);
  exports_cordis_plugin_guest_plugin_guest_error_t ignored;
  return exports_cordis_plugin_guest_plugin_method_plugin_instance_invoke(
      self, callback, call, ret, &ignored);
}

bool exports_cordis_plugin_guest_plugin_method_plugin_instance_close(
    exports_cordis_plugin_guest_plugin_borrow_plugin_instance_t self,
    exports_cordis_plugin_guest_plugin_close_reason_t reason,
    exports_cordis_plugin_guest_plugin_guest_error_t *err) {
  (void) self;
  (void) reason;
  (void) err;
  return true;
}

bool exports_cordis_plugin_guest_plugin_activate(
    exports_cordis_plugin_guest_plugin_own_context_t ctx,
    exports_cordis_plugin_guest_plugin_value_packet_t *config,
    exports_cordis_plugin_guest_plugin_own_plugin_instance_t *ret,
    exports_cordis_plugin_guest_plugin_guest_error_t *err) {
  (void) config;
  uint32_t registration;
  plugin_string_t registration_error;
  cordis_plugin_context_borrow_context_t borrowed = cordis_plugin_context_borrow_context(ctx);
  if (!cordis_plugin_effect_register(borrowed, 7, 1, &registration, &registration_error)) {
    cordis_plugin_context_context_drop_own(ctx);
    plugin_string_set(&err->code, "register");
    *(&err->message) = registration_error;
    return false;
  }
  instance.context = ctx;
  *ret = exports_cordis_plugin_guest_plugin_plugin_instance_new(&instance);
  return true;
}

void exports_cordis_plugin_guest_plugin_plugin_instance_destructor(
    exports_cordis_plugin_guest_plugin_plugin_instance_t *rep) {
  cordis_plugin_context_context_drop_own(rep->context);
}
