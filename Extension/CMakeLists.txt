find_package(nlohmann_json CONFIG REQUIRED)

add_library(MoonShotMemory Memory/Memory.cpp)
add_library(MoonShot::Memory ALIAS MoonShotMemory)
target_link_libraries(MoonShotMemory PUBLIC MoonShot::MoonShot nlohmann_json::nlohmann_json)
target_include_directories(MoonShotMemory PUBLIC "${CMAKE_CURRENT_SOURCE_DIR}/Memory")

add_executable(moon_memory Memory/Main.cpp)
target_link_libraries(moon_memory PRIVATE MoonShot::Memory)

add_executable(moon_memory_test Memory/MemoryTest.cpp)
target_link_libraries(moon_memory_test PRIVATE MoonShot::Memory)
if(WIN32)
    target_link_libraries(moon_memory PRIVATE ws2_32)
endif()
