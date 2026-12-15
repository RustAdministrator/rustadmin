# Apply the Windows controller checks to build-tree copies. Flutter links
# .plugin_symlinks to the shared pub cache, which must remain untouched.
function(rustadmin_prepare_multi_window target)
  find_package(Git REQUIRED)
  get_target_property(plugin_dir ${target} SOURCE_DIR)
  get_target_property(sources ${target} SOURCES)
  set(output "${CMAKE_CURRENT_BINARY_DIR}/multi_window")
  set(staging "${output}/staging")
  file(MAKE_DIRECTORY "${staging}")
  set(files flutter_window.cc multi_window_manager.cc desktop_multi_window_plugin.cpp)
  foreach(source IN LISTS files)
    if(NOT source IN_LIST sources)
      message(FATAL_ERROR "Unexpected desktop_multi_window sources, review the Windows patch")
    endif()
    configure_file("${plugin_dir}/${source}" "${staging}/${source}" @ONLY NEWLINE_STYLE UNIX)
  endforeach()
  configure_file("${CMAKE_CURRENT_LIST_DIR}/desktop_multi_window.patch"
                 "${output}/desktop_multi_window.patch" @ONLY NEWLINE_STYLE UNIX)
  execute_process(
    COMMAND "${CMAKE_COMMAND}" -E env "GIT_CEILING_DIRECTORIES=${output}"
            "${GIT_EXECUTABLE}" apply --no-index "${output}/desktop_multi_window.patch"
    WORKING_DIRECTORY "${staging}"
    RESULT_VARIABLE status
    ERROR_VARIABLE error)
  if(NOT status EQUAL 0)
    message(FATAL_ERROR "Cannot apply the desktop_multi_window Windows patch: ${error}")
  endif()
  foreach(source IN LISTS files)
    file(READ "${plugin_dir}/${source}" original)
    file(READ "${staging}/${source}" patched)
    if(original STREQUAL patched)
      message(FATAL_ERROR "The Windows patch did not change ${source}")
    endif()
    configure_file("${staging}/${source}" "${output}/${source}" COPYONLY)
    list(REMOVE_ITEM sources "${source}")
    list(APPEND sources "${output}/${source}")
  endforeach()
  set_property(TARGET ${target} PROPERTY SOURCES "${sources}")
  target_include_directories(${target} PRIVATE "${plugin_dir}")
endfunction()

rustadmin_prepare_multi_window(desktop_multi_window_plugin)
